//! Replay of stored assistant reasoning, mirroring upstream's per-provider policy:
//! `agent/message_sanitization.py` (`reasoning_replay_route`, `apply_reasoning_content_policy`)
//! for Chat Completions, and `agent/anthropic_message_convert.py` plus
//! `agent/anthropic_thinking_policy.py` (`_extract_preserved_thinking_blocks`,
//! `_manage_thinking_signatures`) for Messages, at the pinned upstream commit.
//!
//! An imported Python assistant turn carries one private `hermes.imported_reasoning` item in
//! `Message::reasoning` holding the `reasoning`, `reasoning_content` and `reasoning_details`
//! columns. Responses replay reads only items with `encrypted_content` and ignores it.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) use hermes_sqlite::IMPORTED_REASONING_TYPE;

fn carrier(items: &[Value]) -> Option<&Value> {
    items
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some(IMPORTED_REASONING_TYPE))
}

fn field<'a>(carrier: Option<&'a Value>, key: &str) -> Option<&'a str> {
    carrier?.get(key)?.as_str()
}

/// Upstream `CONVERSE_ISSUER_TYPE`: a Bedrock Converse assistant turn stores the model that
/// minted its reasoning in `reasoning_details` so another family never receives its sealed blobs.
const CONVERSE_ISSUER_TYPE: &str = "bedrock.native_assistant";

fn converse_issuer(reasoning: &[Value]) -> Option<&str> {
    for item in reasoning {
        if item.get("type").and_then(Value::as_str) == Some(CONVERSE_ISSUER_TYPE) {
            return item.get("model").and_then(Value::as_str);
        }
        if let Some(details) = item.get("reasoning_details").and_then(Value::as_array) {
            for detail in details {
                if detail.get("type").and_then(Value::as_str) == Some(CONVERSE_ISSUER_TYPE) {
                    return detail.get("model").and_then(Value::as_str);
                }
            }
        }
    }
    None
}

/// `reasoning_minted_outside_claude`: an application-profile ARN that could not be resolved is
/// unknown rather than foreign; every other non-Claude model stamp is foreign to Claude.
fn reasoning_minted_outside_claude(issuer: &str) -> bool {
    let trimmed = issuer.trim().to_ascii_lowercase();
    if trimmed.starts_with("arn:") {
        return false;
    }
    !trimmed.contains("claude")
}

/// `_replayable_reasoning_text`: a non-blank `reasoning_content` wins over `reasoning`.
fn replayable_text(carrier: Option<&Value>) -> Option<&str> {
    ["reasoning_content", "reasoning"]
        .into_iter()
        .filter_map(|key| field(carrier, key))
        .find(|text| !text.trim().is_empty())
}

fn host_of(url: &Url) -> String {
    url.host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// `base_url_host_matches`: the host is `domain` or a subdomain of it.
fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

fn any_host(host: &str, domains: &[&str]) -> bool {
    domains.iter().any(|domain| host_matches(host, domain))
}

/// `is_local_endpoint`: loopback, container DNS, unqualified, private, link-local, CGNAT.
fn is_local_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
        || host.ends_with(".docker.internal")
        || host.ends_with(".containers.internal")
        || host.ends_with(".lima.internal")
        || host.ends_with(".local")
        || (!host.is_empty() && !host.contains('.') && !host.contains(':'))
    {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(addr)) => {
            let [a, b, ..] = addr.octets();
            addr.is_private()
                || addr.is_loopback()
                || addr.is_link_local()
                || (a == 100 && (64..=127).contains(&b))
        }
        Ok(IpAddr::V6(addr)) => addr.is_loopback() || (addr.segments()[0] & 0xffc0) == 0xfe80,
        Err(_) => false,
    }
}

/// `needs_reasoning_echo` for the host and model signals (the provider id is not known to
/// the adapters): Kimi, DeepSeek, MiMo and the stealth `missingno` model 400 on a replayed
/// turn without `reasoning_content`.
fn needs_echo(host: &str, model: &str) -> bool {
    let model = model.to_lowercase();
    any_host(host, &["api.kimi.com", "moonshot.ai", "moonshot.cn"])
        || model.contains("deepseek")
        || host_matches(host, "api.deepseek.com")
        || model.contains("mimo")
        || any_host(host, &["api.xiaomimimo.com", "xiaomimimo.com"])
        || model.contains("stealth/missingno")
}

/// The reasoning keys a Chat Completions route reads (`reasoning_replay_route`).
#[derive(Clone, Copy, Debug)]
pub(super) struct ChatRoute {
    pad: bool,
    content: bool,
    text: bool,
    details: bool,
}

impl ChatRoute {
    pub(super) fn resolve(endpoint: &Url, model: &str) -> Self {
        let host = host_of(endpoint);
        let (content, text, details) = if any_host(
            &host,
            &[
                "mistral.ai",
                "groq.com",
                "cerebras.ai",
                "sambanova.ai",
                "hunyuan.cloud.tencent.com",
            ],
        ) {
            (false, false, false)
        } else if host_matches(&host, "fireworks.ai") {
            (true, false, false)
        } else if any_host(
            &host,
            &[
                "openrouter.ai",
                "kilo.ai",
                "ai-gateway.vercel.sh",
                "nousresearch.com",
            ],
        ) {
            (true, true, true)
        } else if any_host(
            &host,
            &[
                "novita.ai",
                "tokenhub.tencentmaas.com",
                "tokenhub-intl.tencentcloudmaas.com",
                "minimax.io",
                "minimaxi.com",
            ],
        ) {
            (true, false, true)
        } else if any_host(&host, &["ollama.com", "upstage.ai"]) || is_local_host(&host) {
            (true, true, false)
        } else {
            (true, false, false)
        };
        Self {
            // A strict route never gets a reasoning key, not even the must-echo pad.
            pad: needs_echo(&host, model) && content,
            content,
            text,
            details,
        }
    }

    /// `apply_reasoning_content_policy` for an assistant wire message.
    pub(super) fn shape(&self, wire: &mut Value, reasoning: &[Value]) {
        let carrier = carrier(reasoning);
        let text = replayable_text(carrier);
        if self.content && (text.is_some() || self.pad) {
            wire["reasoning_content"] = json!(text.unwrap_or(" "));
        }
        if let Some(text) = text.filter(|_| self.text) {
            wire["reasoning"] = json!(text);
        }
        if self.details
            && let Some(Value::Array(details)) = carrier.and_then(|c| c.get("reasoning_details"))
        {
            // Private `*.native_assistant` records never ride the generic wire.
            let kept: Vec<&Value> = details
                .iter()
                .filter(|detail| {
                    !detail
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.ends_with(".native_assistant"))
                })
                .collect();
            if !kept.is_empty() {
                wire["reasoning_details"] = json!(kept);
            }
        }
    }
}

/// `anthropic_thinking_route`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThinkingRoute {
    Kimi,
    Deepseek,
    Native,
    Minimax,
    ThirdParty,
}

const THINKING_TYPES: [&str; 2] = ["thinking", "redacted_thinking"];

fn is_thinking(block: &Value) -> bool {
    block
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| THINKING_TYPES.contains(&kind.trim().to_lowercase().as_str()))
}

pub(super) fn kimi_model(model: &str) -> bool {
    let name = model.trim().to_lowercase();
    let name = name.rsplit('/').next().unwrap_or_default();
    name == "k3"
        || [
            "kimi-",
            "kimi_",
            "moonshot-",
            "moonshot_",
            "k1.",
            "k1-",
            "k2.",
            "k2-",
            "k25",
            "k3.",
            "k3-",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn deepseek_thinking_model(model: &str) -> bool {
    let name = model.trim().to_lowercase();
    let name = name.rsplit('/').next().unwrap_or_default();
    [
        "deepseek-r",
        "deepseek-v4",
        "deepseek_v4",
        "deepseek-pro",
        "deepseek_pro",
        "deepseek-flash",
        "deepseek_flash",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

static FAMILY_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)claude[-_.](opus|sonnet|haiku|fable|mythos)[-_.](\d+)(?:[-_.](\d{1,2})(?:$|[-_.]))?",
    )
    .expect("static regex")
});
static LAST_TURN_ONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)claude[-_.]?3(?:[^0-9]|$)").expect("static regex"));

/// `claude_family_version`: the family and `(major, minor)` of a Claude id.
pub(super) fn claude_family_version(model: &str) -> Option<(String, (u64, u64))> {
    let caps = FAMILY_VERSION.captures(model.trim())?;
    let major = caps[2].parse().unwrap_or(0);
    let minor = caps
        .get(3)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    Some((caps[1].to_lowercase(), (major, minor)))
}

/// `model_preserves_prior_thinking`.
fn model_preserves_prior_thinking(model: &str) -> bool {
    if !model.to_lowercase().contains("claude") || LAST_TURN_ONLY.is_match(model.trim()) {
        return false;
    }
    let Some(caps) = FAMILY_VERSION.captures(model.trim()) else {
        return true;
    };
    let family = caps[1].to_lowercase();
    let major: u64 = caps[2].parse().unwrap_or(0);
    let minor: u64 = caps
        .get(3)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    let floor = match family.as_str() {
        "opus" => (4, 5),
        "sonnet" => (4, 6),
        "haiku" => (5, 5),
        _ => (5, 0),
    };
    (major, minor) >= floor
}

/// The Messages replay decision for one endpoint and model.
#[derive(Clone, Debug)]
pub(super) struct ThinkingReplay {
    route: ThinkingRoute,
    preserve_prior: bool,
    pad: bool,
}

impl ThinkingReplay {
    pub(super) fn resolve(endpoint: &Url, model: &str) -> Self {
        let host = host_of(endpoint);
        let url = endpoint.as_str().to_lowercase();
        let third_party = !url.contains("anthropic.com");
        let nous = host == "inference-api.nousresearch.com";
        let off_anthropic = third_party && !nous;
        let route = if any_host(&host, &["api.kimi.com", "moonshot.ai", "moonshot.cn"])
            || kimi_model(model)
        {
            ThinkingRoute::Kimi
        } else if (host_matches(&host, "api.deepseek.com") && url.contains("/anthropic"))
            || (off_anthropic && deepseek_thinking_model(model))
        {
            ThinkingRoute::Deepseek
        } else if !off_anthropic {
            ThinkingRoute::Native
        } else if url.starts_with("https://api.minimax.io/anthropic")
            || url.starts_with("https://api.minimaxi.com/anthropic")
        {
            ThinkingRoute::Minimax
        } else {
            ThinkingRoute::ThirdParty
        };
        Self {
            route,
            preserve_prior: route == ThinkingRoute::Minimax
                || (route == ThinkingRoute::Native && model_preserves_prior_thinking(model)),
            pad: needs_echo(&host, model),
        }
    }

    /// The thinking blocks an assistant turn replays: the `thinking` and `redacted_thinking`
    /// entries of `reasoning_details`, else (must-echo routes) a block built from
    /// `reasoning_content` with upstream's legacy pad.
    pub(super) fn blocks(&self, reasoning: &[Value], has_calls: bool) -> Vec<Value> {
        let carrier = carrier(reasoning);
        if converse_issuer(reasoning).is_some_and(reasoning_minted_outside_claude) {
            return Vec::new();
        }
        let details: Vec<Value> = carrier
            .and_then(|c| c.get("reasoning_details"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|detail| is_thinking(detail))
            .cloned()
            .collect();
        if !details.is_empty() || !self.pad {
            return details;
        }
        let text = if let Some(existing) = field(carrier, "reasoning_content") {
            if existing.is_empty() { " " } else { existing }
        } else {
            field(carrier, "reasoning")
                .filter(|text| !text.is_empty())
                .filter(|_| !has_calls)
                .unwrap_or(" ")
        };
        vec![json!({"type": "thinking", "thinking": text})]
    }

    /// `assistant_replay_carrier` for a turn with the ordered sidecar: the stored block list
    /// sanitised for request input, with each `tool_use` input re-sourced from the turn's calls.
    /// `None` when the turn has no sidecar or nothing survives, so the caller falls back to
    /// `blocks`.
    pub(super) fn ordered_blocks(
        &self,
        reasoning: &[Value],
        calls: &[hermes_contracts::ToolCall],
    ) -> Option<Vec<Value>> {
        let stored = carrier(reasoning)?
            .get(ORDERED_KEY)?
            .as_array()
            .filter(|blocks| !blocks.is_empty())?;
        let mut out = Vec::with_capacity(stored.len());
        let mut dropped_text = false;
        for block in stored {
            let Some(mut clean) = sanitize_replay_block(block) else {
                dropped_text |= block["type"] == "text";
                continue;
            };
            if clean["type"] == "tool_use"
                && let Some(call) = calls.iter().find(|call| clean["id"] == call.id.as_str())
            {
                clean["input"] = call.arguments.clone();
            }
            out.push(clean);
        }
        if dropped_text && out.iter().all(is_thinking) {
            out.push(json!({"type": "text", "text": "(empty)"}));
        }
        (!out.is_empty()).then_some(out)
    }

    /// `_manage_thinking_signatures`: strip, demote or keep thinking per route. Returns, for
    /// each message, the old block indexes that survive, so callers can remap cache carriers.
    pub(super) fn manage(&self, messages: &mut [Value]) -> Vec<Vec<usize>> {
        let loop_start = current_tool_loop_start(messages);
        let last_assistant = messages
            .iter()
            .rposition(|m| m["role"] == "assistant")
            .unwrap_or(messages.len());
        let loop_start = loop_start.min(last_assistant);
        let mut kept_all = Vec::with_capacity(messages.len());
        for (index, message) in messages.iter_mut().enumerate() {
            let count = message["content"].as_array().map_or(0, Vec::len);
            let mut kept: Vec<usize> = (0..count).collect();
            if message["role"] == "assistant"
                && let Some(blocks) = message["content"].as_array().cloned()
            {
                let strip_all = self.route == ThinkingRoute::ThirdParty
                    || (index < loop_start
                        && !self.preserve_prior
                        && !matches!(self.route, ThinkingRoute::Kimi | ThinkingRoute::Deepseek));
                let mut out = Vec::with_capacity(blocks.len());
                kept.clear();
                for (position, block) in blocks.into_iter().enumerate() {
                    if !is_thinking(&block) {
                        kept.push(position);
                        out.push(block);
                        continue;
                    }
                    let redacted = block["type"] == "redacted_thinking";
                    let signed = if redacted {
                        block.get("data")
                    } else {
                        block.get("signature")
                    }
                    .is_some_and(truthy);
                    let readable = block.get("thinking").is_some_and(truthy);
                    let mut block = block;
                    if let Some(object) = block.as_object_mut() {
                        object.remove("cache_control");
                    }
                    match self.route {
                        _ if strip_all => {}
                        ThinkingRoute::Kimi => {
                            kept.push(position);
                            out.push(block);
                        }
                        ThinkingRoute::Deepseek => {
                            let data = block.get("data").is_some_and(truthy);
                            if !(signed || data) {
                                kept.push(position);
                                out.push(block);
                            }
                        }
                        _ => {
                            if signed {
                                kept.push(position);
                                out.push(block);
                            } else if !redacted && readable {
                                kept.push(position);
                                out.push(json!({"type": "text", "text": block["thinking"]}));
                            }
                        }
                    }
                }
                if out.is_empty() {
                    let placeholder = if strip_all {
                        "(thinking elided)"
                    } else {
                        "(empty)"
                    };
                    out.push(json!({"type": "text", "text": placeholder}));
                }
                message["content"] = Value::Array(out);
            }
            kept_all.push(kept);
        }
        kept_all
    }
}

/// The carrier key holding a live turn's verbatim, ordered content blocks
/// (`anthropic_content_blocks`), kept only for signed thinking interleaved with `tool_use`.
const ORDERED_KEY: &str = "anthropic_content_blocks";

/// The stored Responses assistant message items (`codex_message_items`) of an imported turn.
pub(super) fn message_items(reasoning: &[Value]) -> Option<&[Value]> {
    carrier(reasoning)?
        .get("codex_message_items")?
        .as_array()
        .filter(|items| !items.is_empty())
        .map(Vec::as_slice)
}

/// `_sanitize_replay_block`: whitelist a stored block for request input; unknown types and
/// blank text drop.
pub(super) fn sanitize_replay_block(block: &Value) -> Option<Value> {
    match block.get("type")?.as_str()? {
        "text" => {
            let text = block.get("text")?.as_str()?;
            (!text.trim().is_empty()).then(|| json!({"type": "text", "text": text}))
        }
        "thinking" => {
            let mut out = json!({
                "type": "thinking",
                "thinking": block.get("thinking").cloned().unwrap_or_else(|| json!("")),
            });
            if let Some(signature) = block.get("signature").filter(|s| truthy(s)) {
                out["signature"] = signature.clone();
            }
            Some(out)
        }
        "redacted_thinking" => block
            .get("data")
            .filter(|data| truthy(data))
            .map(|data| json!({"type": "redacted_thinking", "data": data})),
        "tool_use" => Some(json!({
            "type": "tool_use",
            "id": block.get("id").cloned().unwrap_or_else(|| json!("")),
            "name": block.get("name").cloned().unwrap_or_else(|| json!("")),
            "input": block.get("input").cloned().unwrap_or_else(|| json!({})),
        })),
        _ => None,
    }
}

/// The `reasoning` items of a completed live turn (`AnthropicTransport.normalize_response`):
/// one carrier with the joined thinking text and the sanitised thinking blocks as
/// `reasoning_details`, plus the ordered block list when signed thinking interleaves with
/// `tool_use`. Empty when the turn has no thinking.
pub(super) fn live_reasoning(ordered: &[Value]) -> Vec<Value> {
    let details: Vec<&Value> = ordered.iter().filter(|b| is_thinking(b)).collect();
    if details.is_empty() {
        return Vec::new();
    }
    let text: Vec<&str> = details
        .iter()
        .filter(|b| b["type"] == "thinking")
        .filter_map(|b| b["thinking"].as_str())
        .collect();
    let mut carrier = json!({"type": IMPORTED_REASONING_TYPE, "reasoning_details": details});
    if !text.is_empty() {
        carrier["reasoning"] = json!(text.join("\n\n"));
    }
    let signed = details
        .iter()
        .any(|b| b.get("signature").is_some_and(truthy) || b.get("data").is_some_and(truthy));
    if signed && ordered.iter().any(|b| b["type"] == "tool_use") {
        carrier[ORDERED_KEY] = json!(ordered);
    }
    vec![carrier]
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Bool(true) => true,
    }
}

/// Stable fingerprint of one signed thinking block (`type`, `signature`/`data`),
/// mirroring upstream `anthropic_thinking_replay._fingerprint`.
pub(super) fn thinking_fingerprint(block: &Value) -> Option<String> {
    if !is_thinking(block) {
        return None;
    }
    let kind = block.get("type").and_then(Value::as_str)?;
    let value = if kind.eq_ignore_ascii_case("redacted_thinking") {
        block.get("data")
    } else {
        block.get("signature")
    };
    let payload = match value? {
        Value::Null => return None,
        Value::String(text) if text.is_empty() => return None,
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mut hasher = Sha256::new();
    hasher.update(kind.as_bytes());
    hasher.update([0]);
    hasher.update(payload.as_bytes());
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

/// Signed thinking/redacted fingerprints present in request `messages`.
pub(super) fn collect_thinking_fingerprints(messages: &[Value]) -> HashSet<String> {
    let mut found = HashSet::new();
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if let Some(fingerprint) = thinking_fingerprint(block) {
                found.insert(fingerprint);
            }
        }
    }
    found
}

/// `strip_rejected_thinking`: drop rejected thinking blocks from one request
/// copy (`rejected == None` drops every thinking block). Returns per message a
/// map from old block index to the surviving index (or `None` when removed).
pub(super) fn strip_rejected_thinking(
    messages: &mut [Value],
    rejected: Option<&HashSet<String>>,
) -> Vec<Vec<Option<usize>>> {
    let mut remapped = Vec::with_capacity(messages.len());
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array).cloned() else {
            remapped.push(Vec::new());
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let mut kept = Vec::with_capacity(blocks.len());
        let mut map = Vec::with_capacity(blocks.len());
        for block in blocks {
            let remove = if is_thinking(&block) {
                match rejected {
                    None => true,
                    Some(rejected) => thinking_fingerprint(&block)
                        .is_some_and(|fingerprint| rejected.contains(&fingerprint)),
                }
            } else {
                false
            };
            if remove {
                map.push(None);
            } else {
                map.push(Some(kept.len()));
                kept.push(block);
            }
        }
        if kept.is_empty() && role == "assistant" {
            kept.push(json!({"type": "text", "text": "(thinking elided)"}));
        }
        message["content"] = Value::Array(kept);
        remapped.push(map);
    }
    remapped
}

/// The classifier's signature/redacted-thinking rejection wording.
pub(super) fn is_thinking_signature_rejection(body: &str) -> bool {
    let text = body.to_ascii_lowercase();
    if text.contains("thinking_signature_invalid")
        || (text.contains("invalid") && text.contains("signature") && text.contains("thinking"))
    {
        return true;
    }
    text.contains("redacted_thinking")
        && (text.contains("invalid") || text.contains("validationexception"))
}

/// `_current_tool_loop_start`.
fn current_tool_loop_start(messages: &[Value]) -> usize {
    for (index, message) in messages.iter().enumerate().rev() {
        if message["role"] != "user" {
            continue;
        }
        let has_result = message["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"));
        if !has_result {
            return index + 1;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn imported() -> Vec<Value> {
        vec![json!({
            "type": IMPORTED_REASONING_TYPE,
            "reasoning": "r", "reasoning_content": "rc",
            "reasoning_details": [
                {"type": "reasoning.summary", "summary": "s"},
                {"type": "hermes.native_assistant", "x": 1}
            ],
        })]
    }

    #[test]
    fn chat_route_carriers_follow_the_host() {
        let shaped = |host: &str| {
            let mut wire = json!({"role": "assistant", "content": "x"});
            ChatRoute::resolve(&url(host), "m").shape(&mut wire, &imported());
            wire
        };
        let strict = shaped("https://api.groq.com/v1");
        assert!(strict.get("reasoning_content").is_none() && strict.get("reasoning").is_none());
        let fireworks = shaped("https://api.fireworks.ai/v1");
        assert_eq!(fireworks["reasoning_content"], "rc");
        assert!(fireworks.get("reasoning").is_none());
        let gateway = shaped("https://openrouter.ai/api/v1");
        assert_eq!(gateway["reasoning"], "rc");
        assert_eq!(
            gateway["reasoning_details"],
            json!([{"type": "reasoning.summary", "summary": "s"}])
        );
        let vendor = shaped("https://api.minimax.io/v1");
        assert!(vendor.get("reasoning").is_none() && vendor.get("reasoning_details").is_some());
        let remote = shaped("https://example.com/v1");
        assert_eq!(remote["reasoning_content"], "rc");
        assert!(remote.get("reasoning").is_none());
        assert_eq!(shaped("http://10.0.0.5:8080/v1")["reasoning"], "rc");
    }

    #[test]
    fn strict_routes_never_get_the_pad() {
        let mut wire = json!({"role": "assistant", "content": "x"});
        ChatRoute::resolve(&url("https://api.deepseek.com/v1"), "deepseek-chat")
            .shape(&mut wire, &[]);
        assert_eq!(wire["reasoning_content"], " ");
        let mut wire = json!({"role": "assistant", "content": "x"});
        ChatRoute::resolve(&url("https://api.groq.com/v1"), "deepseek-r1").shape(&mut wire, &[]);
        assert!(wire.get("reasoning_content").is_none());
    }

    fn thinking_turn() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "thinking", "thinking": "u"},
                {"type": "text", "text": "x"}
            ]}),
            json!({"role": "user", "content": "b"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t2", "signature": "s2"},
                {"type": "text", "text": "y"}
            ]}),
            json!({"role": "user", "content": "c"}),
        ]
    }

    #[test]
    fn native_route_keeps_signed_thinking_and_demotes_unsigned() {
        let replay = ThinkingReplay::resolve(
            &url("https://api.anthropic.com/v1/messages"),
            "claude-opus-4-6",
        );
        let mut messages = thinking_turn();
        let kept = replay.manage(&mut messages);
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "thinking", "thinking": "t", "signature": "s"},
                {"type": "text", "text": "u"},
                {"type": "text", "text": "x"}
            ])
        );
        assert_eq!(kept[1], vec![0, 1, 2]);
        assert_eq!(messages[3]["content"][0]["signature"], "s2");
    }

    #[test]
    fn last_turn_only_models_strip_historical_thinking() {
        let replay = ThinkingReplay::resolve(
            &url("https://api.anthropic.com/v1/messages"),
            "claude-3-5-haiku",
        );
        let mut messages = thinking_turn();
        let kept = replay.manage(&mut messages);
        assert_eq!(
            messages[1]["content"],
            json!([{"type": "text", "text": "x"}])
        );
        assert_eq!(kept[1], vec![2]);
        assert_eq!(messages[3]["content"][0]["signature"], "s2");
    }

    #[test]
    fn prior_thinking_models_follow_the_version_floor() {
        for (model, keeps) in [
            ("claude-opus-4-5", true),
            ("claude-opus-4-1", false),
            ("claude-sonnet-4-6", true),
            ("claude-sonnet-4-20250514", false),
            ("claude-haiku-5-5", true),
            ("claude-3-7-sonnet", false),
            ("gpt-5", false),
        ] {
            assert_eq!(model_preserves_prior_thinking(model), keeps, "{model}");
        }
    }

    #[test]
    fn minimax_replays_signed_blocks_and_relays_strip_them() {
        let minimax = ThinkingReplay::resolve(
            &url("https://api.minimax.io/anthropic/v1/messages"),
            "MiniMax-M2",
        );
        let mut messages = thinking_turn();
        minimax.manage(&mut messages);
        assert_eq!(messages[1]["content"][0]["signature"], "s");
        let relay = ThinkingReplay::resolve(
            &url("https://relay.example.com/v1/messages"),
            "claude-opus-4-6",
        );
        let mut messages = thinking_turn();
        relay.manage(&mut messages);
        assert_eq!(
            messages[3]["content"],
            json!([{"type": "text", "text": "y"}])
        );
    }
    #[test]
    fn foreign_bedrock_issuer_drops_thinking_for_claude_messages() {
        let replay = ThinkingReplay::resolve(
            &url("https://bedrock-runtime.us-east-1.amazonaws.com"),
            "global.anthropic.claude-opus-5-5",
        );
        let carrier = |issuer: Option<&str>| {
            let mut details = vec![json!({
                "type": "thinking", "thinking": "sealed", "signature": "sig"
            })];
            if let Some(issuer) = issuer {
                details.push(json!({"type": CONVERSE_ISSUER_TYPE, "model": issuer}));
            }
            vec![json!({
                "type": IMPORTED_REASONING_TYPE,
                "reasoning": "sealed",
                "reasoning_content": "sealed",
                "reasoning_details": details,
            })]
        };
        assert!(
            replay
                .blocks(&carrier(Some("us.openai.gpt-6.1-sol")), false)
                .is_empty()
        );
        assert_eq!(
            replay
                .blocks(&carrier(Some("us.anthropic.claude-sonnet-4-6")), false)
                .len(),
            1
        );
        assert_eq!(replay.blocks(&carrier(None), false).len(), 1);
        let arn = "arn:aws:bedrock:us-east-1:123456789012:application-inference-profile/abc";
        assert_eq!(replay.blocks(&carrier(Some(arn)), false).len(), 1);
        // Ordered content-block sidecars keep their stored order regardless of the stamp.
        let mut nested = carrier(Some("us.openai.gpt-6.1-sol"));
        if let Some(carrier) = nested.first_mut() {
            carrier["anthropic_content_blocks"] = json!([
                {"type": "thinking", "thinking": "sealed", "signature": "sig"},
                {"type": "text", "text": "answer"}
            ]);
        }
        let ordered = replay
            .ordered_blocks(&nested, &[])
            .expect("ordered sidecar");
        assert_eq!(ordered.len(), 2);
    }
}
