//! Prompt-caching request policy for the Messages adapter.
//!
//! Mirrors upstream `agent/prompt_caching.py` (`apply_anthropic_cache_control`,
//! `build_prompt_cache_plan`, `effective_cache_ttl`) and
//! `agent_runtime_helpers.anthropic_prompt_cache_policy` for the `anthropic_messages` transport,
//! where the native layout puts markers on inner content blocks.

use hermes_config::model::{CacheTtl, CacheTtlCeilings};
use hermes_config::providers::CustomProviders;
use hermes_contracts::Message;
use reqwest::Url;
use serde_json::{Value, json};

use crate::api_mode::ApiMode;
use crate::prompt_cache::{
    CachePolicyInput, auto_start_cache_ttl, find_stable_prefix, resolve_cache_policy,
};

/// Breakpoints Anthropic accepts per request.
const BREAKPOINTS: usize = 4;

/// The block that carries a history message's breakpoint in the converted request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Carrier {
    pub message: usize,
    pub block: usize,
}

/// Session-local prompt-cache settings, resolved into a [`Plan`] per request.
#[derive(Clone, Debug)]
pub(super) struct Policy {
    pub setting: CacheTtl,
    /// True while the operator setting was `auto` (even after the adaptive start/upgrade).
    pub auto: bool,
    /// True for a human-paced `auto` chat that starts on 5m and may upgrade to 1h.
    pub adaptive: bool,
    pub provider: Option<String>,
    /// The configured route base URL (without the `/v1/messages` suffix) used for custom-provider
    /// capability lookup and route names.
    pub base_url: String,
    pub custom_providers: CustomProviders,
    pub route_ceilings: CacheTtlCeilings,
    pub static_system_prefix: Option<String>,
    pub session_system_prompt: Option<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            setting: CacheTtl::Auto,
            auto: true,
            adaptive: false,
            provider: None,
            base_url: String::new(),
            custom_providers: CustomProviders::default(),
            route_ceilings: CacheTtlCeilings::new(),
            static_system_prefix: None,
            session_system_prompt: None,
        }
    }
}

impl Policy {
    /// Apply the configured source to an `auto` setting: a human chat starts on 5m and is marked
    /// adaptive; machine-paced sessions keep 5m without an upgrade path.
    pub fn apply_source(&mut self, source: Option<&str>) {
        if self.setting == CacheTtl::Auto {
            let (start, adaptive) = auto_start_cache_ttl(source);
            self.setting = start;
            self.adaptive = adaptive;
        }
    }

    pub fn set_ttl(&mut self, ttl: CacheTtl) {
        self.setting = ttl;
    }

    pub(super) fn plan(&self, endpoint: &Url, model: &str, api_mode: ApiMode) -> Option<Plan> {
        let base_url = if self.base_url.is_empty() {
            endpoint.as_str()
        } else {
            self.base_url.as_str()
        };
        let decision = resolve_cache_policy(CachePolicyInput {
            setting: self.setting,
            auto: self.auto,
            provider: self.provider.as_deref(),
            base_url,
            model,
            api_mode,
            route_ceilings: &self.route_ceilings,
            custom_providers: Some(&self.custom_providers),
        });
        if !decision.enabled {
            return None;
        }
        let one_hour = decision.ttl == CacheTtl::OneHour;
        let marker = if one_hour {
            json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            json!({"type": "ephemeral"})
        };
        Some(Plan {
            marker,
            direct_native: decision.direct_native_tool_cache,
            static_system_prefix: self.static_system_prefix.clone(),
            session_system_prompt: self.session_system_prompt.clone(),
        })
    }
}

/// A resolved caching decision for one destination/request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Plan {
    marker: Value,
    /// `api.anthropic.com` accepts a marker on the tools array
    /// (`_direct_native_anthropic_tool_cache_capability`).
    direct_native: bool,
    static_system_prefix: Option<String>,
    session_system_prompt: Option<String>,
}

impl Plan {
    /// Place the breakpoints on a built request body (`messages`, `system`, `tools`).
    pub(super) fn decorate(&self, body: &mut Value, history: &[Message], carriers: &[Carrier]) {
        let has_tools = body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty());
        if self.direct_native && has_tools {
            // Tool-cache layout: only the static system prefix carries a system-side marker; the
            // suffix budget is spent on the tools array.
            if body.get("system").is_some() {
                self.mark_system(body, false, false, true);
            }
            if let Some(last) = body["tools"]
                .as_array_mut()
                .and_then(|tools| tools.last_mut())
            {
                last["cache_control"] = self.marker.clone();
            }
            let endpoints = completed_endpoints(history);
            let skip = endpoints.len().saturating_sub(2);
            for index in &endpoints[skip..] {
                self.mark(body, carriers[*index]);
            }
        } else {
            let non_system = carriers.len();
            let used = if body.get("system").is_some() {
                self.mark_system(body, true, true, non_system < 2)
            } else {
                0
            };
            let budget = BREAKPOINTS.saturating_sub(used);
            let skip = carriers.len().saturating_sub(budget);
            for carrier in &carriers[skip..] {
                self.mark(body, *carrier);
            }
        }
        split_unmarked_scaffolds(body);
    }

    /// Mark the system prompt, splitting at the static prefix (and session-prompt tail) when the
    /// content carries them. Returns the number of markers applied.
    fn mark_system(
        &self,
        body: &mut Value,
        mark_suffix: bool,
        fallback_to_whole: bool,
        mark_session_end: bool,
    ) -> usize {
        let Some(content) = body
            .get("system")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return 0;
        };
        if let Some(prefix) = self
            .static_system_prefix
            .as_deref()
            .filter(|prefix| !prefix.is_empty())
            && content.starts_with(prefix)
        {
            let suffix = &content[prefix.len()..];
            if mark_suffix
                && let Some(session) = self
                    .session_system_prompt
                    .as_deref()
                    .filter(|session| content.starts_with(session))
                && !session[prefix.len()..].trim().is_empty()
                && !content[session.len()..].trim().is_empty()
            {
                let mut middle = text_part(&session[prefix.len()..]);
                if mark_session_end {
                    middle["cache_control"] = self.marker.clone();
                }
                let mut tail = text_part(&content[session.len()..]);
                tail["cache_control"] = self.marker.clone();
                let mut first = text_part(prefix);
                first["cache_control"] = self.marker.clone();
                body["system"] = json!([first, middle, tail]);
                return if mark_session_end { 3 } else { 2 };
            }
            if !suffix.trim().is_empty() {
                let mut first = text_part(prefix);
                first["cache_control"] = self.marker.clone();
                let mut second = text_part(suffix);
                if mark_suffix {
                    second["cache_control"] = self.marker.clone();
                }
                body["system"] = json!([first, second]);
                return if mark_suffix { 2 } else { 1 };
            }
        } else if !fallback_to_whole {
            return 0;
        }
        if content.is_empty() {
            return 0;
        }
        let mut part = text_part(&content);
        part["cache_control"] = self.marker.clone();
        body["system"] = json!([part]);
        1
    }

    fn mark(&self, body: &mut Value, carrier: Carrier) {
        let Some(message) = body["messages"].get_mut(carrier.message) else {
            return;
        };
        let role = message["role"].as_str().unwrap_or("").to_owned();
        if let Some(text) = message["content"].as_str().map(str::to_owned) {
            if role == "user"
                && let Some(prefix) = find_stable_prefix(&text)
            {
                let mut first = text_part(&prefix);
                first["cache_control"] = self.marker.clone();
                let tail = text_part(&text[prefix.len()..]);
                message["content"] = json!([first, tail]);
                return;
            }
            message["content"] = json!([{
                "type": "text",
                "text": text,
                "cache_control": self.marker.clone(),
            }]);
            return;
        }
        if role == "user"
            && let Some(blocks) = message["content"].as_array_mut()
            && let Some(block) = blocks.get(carrier.block)
            && block["type"] == "text"
            && let Some(text) = block["text"].as_str().map(str::to_owned)
            && let Some(prefix) = find_stable_prefix(&text)
        {
            let mut first = text_part(&prefix);
            first["cache_control"] = self.marker.clone();
            let tail = text_part(&text[prefix.len()..]);
            blocks.splice(carrier.block..=carrier.block, [first, tail]);
            return;
        }
        if let Some(blocks) = message["content"].as_array_mut()
            && let Some(block) = blocks.get_mut(carrier.block)
        {
            block["cache_control"] = self.marker.clone();
        }
    }
}

fn text_part(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// Split every registered scaffold message as `[scaffold, tail]` parts, marked or not, so a split
/// message keeps byte-identical parts after the rolling marker window moves past it.
fn split_unmarked_scaffolds(body: &mut Value) {
    let Some(messages) = body["messages"].as_array_mut() else {
        return;
    };
    for message in messages {
        if message["role"] != "user" {
            continue;
        }
        if let Some(text) = message["content"].as_str().map(str::to_owned)
            && let Some(prefix) = find_stable_prefix(&text)
        {
            message["content"] = json!([text_part(&prefix), text_part(&text[prefix.len()..]),]);
            continue;
        }
        let Some(blocks) = message["content"].as_array_mut() else {
            continue;
        };
        let mut index = 0;
        while index < blocks.len() {
            if blocks[index]["type"] == "text"
                && let Some(text) = blocks[index]["text"].as_str().map(str::to_owned)
                && let Some(prefix) = find_stable_prefix(&text)
            {
                let marker = blocks[index].get("cache_control").cloned();
                let mut first = text_part(&prefix);
                if let Some(marker) = marker {
                    first["cache_control"] = marker;
                }
                blocks.splice(index..=index, [first, text_part(&text[prefix.len()..])]);
                index += 2;
            } else {
                index += 1;
            }
        }
    }
}

fn tool_run_end(history: &[Message], start: usize) -> usize {
    let mut end = start;
    while matches!(history.get(end), Some(Message::Tool { .. })) {
        end += 1;
    }
    end
}

/// Ends of completed tool runs and ordinary turns (`_completed_transaction_endpoint_indexes`).
fn completed_endpoints(history: &[Message]) -> Vec<usize> {
    let mut endpoints = Vec::new();
    let mut index = 0;
    while index < history.len() {
        match &history[index] {
            Message::AssistantToolCalls { calls, .. } if !calls.is_empty() => {
                let end = tool_run_end(history, index + 1);
                if end > index + 1 {
                    endpoints.push(end - 1);
                }
                index = end;
            }
            Message::Tool { .. } => index = tool_run_end(history, index),
            message => {
                let open = match message {
                    Message::User { .. } => index + 1 < history.len(),
                    Message::Assistant { content, .. } => content.is_empty(),
                    Message::AssistantToolCalls { content, .. } => {
                        content.as_deref().is_none_or(str::is_empty)
                    }
                    Message::Tool { .. } => false,
                };
                if !open {
                    endpoints.push(index);
                }
                index += 1;
            }
        }
    }
    endpoints
}
