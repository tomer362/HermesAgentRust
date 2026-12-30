//! Provider request-time policy: reasoning extras, profile-declared effort vocabularies,
//! default headers and small wire callbacks.
//!
//! Mirrors the declarative provider-profile hooks in upstream `providers/base.py`,
//! `agent/reasoning_effort.py`, `agent/lmstudio_reasoning.py`,
//! `agent/provider_route_hooks.py` and the bundled `plugins/model-providers/*` profiles.
//! The Rust port has no dynamic provider plugins, so the same policy is dispatched from one
//! bounded table here and wired into the three wire adapters. Pure decisions live in
//! [`build_request_plan`], [`declared_efforts`], [`default_headers`] and the probe caches in
//! [`crate::probes`], which keeps probes injectable for tests.
//!
//! Bounded gaps vs upstream: runtime plugin profiles/callbacks (hosted plugins, credential
//! refresh hooks), live OpenRouter/Nous catalog fetches (injectable [`capabilities::ReasoningCapabilities`]
//! stand in), background HTTP warming of the Router catalog mirror (memory + per-profile
//! `<profile>/cache/router_catalog.json` disk mirror seeded through [`seed_router_efforts`] /
//! [`seed_router_efforts_for_profile`]), provider-derived runtime base URLs (Kimi
//! `sk-kimi-` → `api.kimi.com`, cached Z.AI base URLs, Actual's macOS CA bundle), provider
//! `default_max_tokens`/`fixed_temperature` application, and user `model.default_headers` on
//! auxiliary routes. Native Gemini/Vertex/Bedrock/Azure wire adapters are implemented in
//! [`crate::model`]; their partial policy coverage (Gemini thinkingConfig, Bedrock guardrails)
//! is noted in `docs/parity/NATIVE_PROVIDER_ADAPTERS_PARITY.md`. Built-in Anthropic, Responses and
//! prompt-cache behavior is otherwise unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

use reqwest::Url;
use serde_json::{Map, Value, json};

use hermes_config::model::ReasoningConfig;

use crate::api_mode::ApiMode;
use crate::capabilities::{
    self, ACTUAL_RELAY_EFFORTS, DEEPSEEK_V4_EFFORTS, DEEPSEEK_V4_OVERRIDES, EFFORT_LADDER,
    GLM_5_2_TOKENS, GLM_5_3_TOKENS, GLM52_EFFORTS, GLM52_OVERRIDES, GLM53_EFFORTS, GLM53_OVERRIDES,
    KIMI_K2_EFFORTS, KIMI_K3_EFFORTS, KIMI_K3_OVERRIDES, META_AI_EFFORTS, NEBIUS_EFFORTS,
    OLLAMA_CLOUD_EFFORTS, OLLAMA_CLOUD_OVERRIDES, OPENAI_COMPAT_WIRE_EFFORTS, OX_ALPHA_EFFORTS,
    OX_ALPHA_OVERRIDES, SOLAR_EFFORTS,
};
use crate::provider_data;
use crate::registry;

const REFERER: &str = "https://hermes-agent.nousresearch.com";
const TITLE: &str = "Hermes Agent";
const GROK_MODEL_PREFIXES: [&str; 2] = ["x-ai/grok-", "xai/grok-"];

/// A provider-neutral reasoning request (the wire-side form of `agent.reasoning_effort`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReasoningRequest {
    /// `Some(false)` is the explicit disable; `None`/`Some(true)` means enabled unless an effort
    /// of `"none"` is present (providers handle that alias where their wire has one).
    pub enabled: Option<bool>,
    pub effort: Option<String>,
}

impl ReasoningRequest {
    /// From parsed config: `None` stays `None` (unset), disabled maps to `enabled: false`, and an
    /// effort keeps its trimmed spelling (custom/bespoke levels must reach bespoke relays).
    pub fn from_config(config: Option<&ReasoningConfig>) -> Option<Self> {
        match config? {
            ReasoningConfig::Disabled => Some(Self {
                enabled: Some(false),
                effort: None,
            }),
            ReasoningConfig::Effort(level) => {
                let effort = level.trim();
                Some(Self {
                    enabled: Some(true),
                    effort: (!effort.is_empty()).then(|| effort.to_owned()),
                })
            }
        }
    }

    pub fn from_parts(enabled: Option<bool>, effort: Option<&str>) -> Self {
        let effort = effort.map(str::trim).filter(|value| !value.is_empty());
        Self {
            enabled,
            effort: effort.map(str::to_owned),
        }
    }

    pub fn effort(&self) -> Option<&str> {
        self.effort
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn effort_lower(&self) -> Option<String> {
        self.effort().map(|value| value.to_ascii_lowercase())
    }

    pub fn is_disabled(&self) -> bool {
        self.enabled == Some(false)
    }

    /// The user's explicit effort, or `None` when disabled/absent (upstream `requested_effort`).
    pub fn requested_effort(&self) -> Option<String> {
        if self.is_disabled() {
            return None;
        }
        self.effort_lower()
    }

    /// The nested `reasoning` object shape used by OpenAI-compatible fallbacks/profiles.
    pub fn reasoning_object(&self, default_effort: Option<&str>) -> Map<String, Value> {
        let mut object = Map::new();
        if self.is_disabled() {
            object.insert("enabled".to_owned(), Value::Bool(false));
            return object;
        }
        object.insert("enabled".to_owned(), Value::Bool(true));
        if let Some(effort) = self.effort() {
            object.insert("effort".to_owned(), Value::String(effort.to_owned()));
        } else if let Some(effort) = default_effort {
            object.insert("effort".to_owned(), Value::String(effort.to_owned()));
        }
        object
    }
}

impl From<&ReasoningConfig> for ReasoningRequest {
    fn from(config: &ReasoningConfig) -> Self {
        ReasoningRequest::from_config(Some(config)).unwrap_or_default()
    }
}

/// Inputs to the provider request policy for one request.
#[derive(Clone, Debug, Default)]
pub struct ProviderRequestContext<'a> {
    pub provider: Option<&'a str>,
    pub base_url: &'a str,
    pub model: &'a str,
    pub reasoning: Option<&'a ReasoningRequest>,
    /// Explicit override; when `None` the host/profile gate resolves it.
    pub supports_reasoning: Option<bool>,
    pub lmstudio_reasoning_options: Option<&'a [String]>,
    pub ollama_supports_thinking: Option<bool>,
    pub session_id: Option<&'a str>,
    pub cache_scope_id: Option<&'a str>,
    pub provider_preferences: Option<&'a Value>,
    pub openrouter_min_coding_score: Option<&'a Value>,
    pub ollama_num_ctx: Option<u32>,
    pub qwen_session_metadata: Option<&'a Value>,
    /// Injected OpenRouter/Nous catalog reasoning capabilities (live catalog is not ported).
    pub openrouter_capabilities: Option<&'a capabilities::ReasoningCapabilities>,
    pub nous_capabilities: Option<&'a capabilities::ReasoningCapabilities>,
    /// Auxiliary calls never take a profile's `default_reasoning_config`.
    pub is_auxiliary: bool,
}

impl<'a> ProviderRequestContext<'a> {
    pub fn new(provider: Option<&'a str>, base_url: &'a str, model: &'a str) -> Self {
        Self {
            provider,
            base_url,
            model,
            ..Self::default()
        }
    }
}

/// Additions a provider policy makes to one request body/headers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderRequestPlan {
    /// Resolved canonical profile name (or `custom` for named custom routes).
    pub profile: Option<String>,
    /// Upstream `extra_body` additions (merged into the HTTP JSON body on direct clients).
    pub extra_body: Map<String, Value>,
    /// Upstream top-level kwargs (merged into the HTTP JSON body; `model` can be rewritten).
    pub top_level: Map<String, Value>,
    /// Per-request headers (e.g. OpenRouter xAI cache affinity).
    pub headers: Vec<(String, String)>,
    /// Effective reasoning config after applying a profile default.
    pub reasoning: Option<ReasoningRequest>,
    pub supports_reasoning: bool,
}

impl ProviderRequestPlan {
    /// Merge `extra_body` and `top_level` into a direct JSON request body.
    pub fn apply_to_body(&self, body: &mut Value) {
        let Some(object) = body.as_object_mut() else {
            return;
        };
        for (key, value) in &self.extra_body {
            object.insert(key.clone(), value.clone());
        }
        for (key, value) in &self.top_level {
            object.insert(key.clone(), value.clone());
        }
    }

    pub fn is_empty(&self) -> bool {
        self.extra_body.is_empty() && self.top_level.is_empty() && self.headers.is_empty()
    }
}

fn host_of(base_url: &str) -> String {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
        })
        .or_else(|| registry::base_url_hostname(base_url))
        .unwrap_or_default()
}

fn host_matches(host: &str, domain: &str) -> bool {
    !host.is_empty()
        && (host == domain
            || host
                .strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.')))
}

fn host_profile_name(base_url: &str) -> Option<String> {
    let profile = registry::profile_for_host(base_url)?;
    Some(profile.name.to_owned())
}

/// Canonical profile name for a route: explicit provider name/alias first (with named custom
/// routes resolving to `custom`), then a host claim when no provider was named. Returns `None`
/// only for an unclaimed route with no provider name.
pub fn resolve_profile_name(provider: Option<&str>, base_url: &str) -> Option<String> {
    let raw = provider.unwrap_or("").trim();
    let lower = raw.to_ascii_lowercase();
    if lower.is_empty() || lower == "auto" {
        return host_profile_name(base_url);
    }
    if lower == "custom" || lower.starts_with("custom:") {
        return Some("custom".to_owned());
    }
    if let Some(profile) = registry::route_profile(&lower).or_else(|| registry::profile(&lower)) {
        return Some(profile.name.to_owned());
    }
    let normalized = hermes_config::providers::normalize_name(&lower);
    if normalized != lower
        && let Some(profile) =
            registry::route_profile(&normalized).or_else(|| registry::profile(&normalized))
    {
        return Some(profile.name.to_owned());
    }
    if let Some(data) = provider_data::resolve_provider_data(&lower) {
        return Some(data.name.to_owned());
    }
    // A configured named custom provider has no registered profile of its own and shares the
    // generic `custom` wire policy (upstream `get_provider_profile` falls back to custom).
    Some("custom".to_owned())
}

fn profile_default_reasoning(
    profile: &str,
    provider: Option<&str>,
    model: &str,
) -> Option<ReasoningRequest> {
    let config = match profile {
        "custom" => ReasoningRequest {
            enabled: Some(true),
            effort: Some("medium".to_owned()),
        },
        "tencent-tokenhub" => ReasoningRequest {
            enabled: Some(true),
            effort: Some("high".to_owned()),
        },
        _ => return None,
    };
    let provider_id = provider.unwrap_or(profile);
    if capabilities::model_capabilities(provider_id, model).and_then(|caps| caps.supports_reasoning)
        == Some(false)
    {
        return None;
    }
    Some(config)
}

fn serialized_reasoning(r: &ReasoningRequest, default_effort: Option<&str>) -> Value {
    Value::Object(r.reasoning_object(default_effort))
}

fn clamp(effort: Option<&str>, supported: &[&str], overrides: &[(&str, &str)]) -> Option<String> {
    capabilities::clamp_effort(effort, supported, overrides)
}

fn reasoning_toggle(
    reasoning: Option<&ReasoningRequest>,
    efforts: &[&str],
    overrides: &[(&str, &str)],
    always_emit_toggle: bool,
) -> (Map<String, Value>, Map<String, Value>) {
    let mut extra = Map::new();
    let mut top = Map::new();
    if reasoning.is_some_and(ReasoningRequest::is_disabled) {
        extra.insert("thinking".to_owned(), json!({"type": "disabled"}));
        return (extra, top);
    }
    let effort = reasoning.and_then(ReasoningRequest::requested_effort);
    let clamped = if effort.as_deref() == Some("none") {
        None
    } else {
        clamp(effort.as_deref(), efforts, overrides)
    };
    if let Some(clamped) = clamped.as_deref()
        && efforts.contains(&clamped)
    {
        if always_emit_toggle {
            extra.insert("thinking".to_owned(), json!({"type": "enabled"}));
        }
        top.insert(
            "reasoning_effort".to_owned(),
            Value::String(clamped.to_owned()),
        );
    } else {
        extra.insert("thinking".to_owned(), json!({"type": "enabled"}));
    }
    (extra, top)
}

fn deepseek_extras(
    reasoning: Option<&ReasoningRequest>,
    model: &str,
) -> (Map<String, Value>, Map<String, Value>) {
    if !capabilities::deepseek_model_supports_thinking(model) {
        return (Map::new(), Map::new());
    }
    let (extras, top) =
        reasoning_toggle(reasoning, DEEPSEEK_V4_EFFORTS, DEEPSEEK_V4_OVERRIDES, true);
    let effort = reasoning
        .and_then(ReasoningRequest::effort_lower)
        .unwrap_or_default();
    if reasoning.is_some() && matches!(effort.as_str(), "none" | "false" | "disabled") {
        let mut extra = Map::new();
        extra.insert("thinking".to_owned(), json!({"type": "disabled"}));
        return (extra, Map::new());
    }
    (extras, top)
}

fn is_glm_thinking_capable(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("glm-") else {
        return false;
    };
    let mut major = String::new();
    let mut minor = String::new();
    let mut in_minor = false;
    for ch in rest.chars() {
        if ch.is_ascii_digit() {
            if in_minor {
                minor.push(ch);
            } else {
                major.push(ch);
            }
        } else if ch == '.' && !in_minor && !major.is_empty() {
            in_minor = true;
        } else {
            break;
        }
    }
    let major: u32 = major.parse().unwrap_or(0);
    let minor: u32 = minor.parse().unwrap_or(0);
    (major, minor) >= (4, 5)
}

fn zai_effort(reasoning: Option<&ReasoningRequest>, model: &str) -> Option<String> {
    let effort = reasoning.and_then(ReasoningRequest::requested_effort)?;
    if effort == "none" {
        return None;
    }
    let (efforts, overrides, floor): (&[&str], &[(&str, &str)], &str) =
        if capabilities::glm_has_token(model, GLM_5_3_TOKENS) {
            (GLM53_EFFORTS, GLM53_OVERRIDES, "low")
        } else {
            (GLM52_EFFORTS, GLM52_OVERRIDES, "high")
        };
    let clamped = clamp(Some(&effort), efforts, overrides)?;
    Some(if efforts.contains(&clamped.as_str()) {
        clamped
    } else {
        floor.to_owned()
    })
}

fn dashscope_preserve_thinking(model: &str) -> Map<String, Value> {
    let mut extra = Map::new();
    let m = model.trim().to_ascii_lowercase();
    if ["qwen3.6", "qwen3.7", "qwen3.8", "kimi-k2.6", "kimi-k2.7"]
        .iter()
        .any(|token| m.contains(token))
    {
        extra.insert("preserve_thinking".to_owned(), Value::Bool(true));
    } else if m.starts_with("glm-5") {
        extra.insert("clear_thinking".to_owned(), Value::Bool(false));
    }
    extra
}

fn flat_model(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn minimax_global_openai_url(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    url.host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("api.minimax.io"))
        && url.path().trim_end_matches('/').eq_ignore_ascii_case("/v1")
}

fn looks_like_ollama_endpoint(base_url: &str) -> bool {
    let raw = base_url.trim();
    if raw.is_empty() {
        return false;
    }
    let with_scheme = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("//{raw}")
    };
    let Ok(url) = Url::parse(&with_scheme) else {
        return false;
    };
    if url.port() == Some(11434) {
        return true;
    }
    let host = url
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    !host.is_empty()
        && (host == "ollama.com"
            || host.ends_with(".ollama.com")
            || host.split('.').any(|label| label == "ollama"))
}

fn anthropic_reasoning_mandatory(model: &str) -> bool {
    const OPTIONAL: [&str; 15] = [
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
        "claude-haiku-4.5",
    ];
    let m = model.to_ascii_lowercase();
    if !m.starts_with("anthropic/") && !m.starts_with("claude") && !m.contains("claude") {
        return false;
    }
    !OPTIONAL.iter().any(|substring| m.contains(substring))
}

fn openrouter_pin(model: &str) -> Option<(&'static str, &'static [&'static str])> {
    const BASES: [&str; 2] = ["openai/gpt-6-astra", "openai/gpt-6-astra-pro"];
    const BASE_ONLY: &[&str] = &["openai", "azure", "azure/us"];
    const FAST: &[&str] = &["openai/fast"];
    const FLEX: &[&str] = &["openai/flex"];
    for base in BASES {
        if model == base {
            return Some((base, BASE_ONLY));
        }
        if model == format!("{base}-fast") {
            return Some((base, FAST));
        }
        if model == format!("{base}-flex") {
            return Some((base, FLEX));
        }
    }
    None
}

fn clamp_openrouter_to_catalog(
    reasoning: &ReasoningRequest,
    model: &str,
    caps: Option<&capabilities::ReasoningCapabilities>,
) -> Option<ReasoningRequest> {
    let Some(caps) = caps else {
        return Some(reasoning.clone());
    };
    if caps.supports_reasoning != Some(true) {
        return Some(reasoning.clone());
    }
    let effort = reasoning.effort_lower();
    let disabled = reasoning.is_disabled() || effort.as_deref() == Some("none");
    if effort.is_none() && !disabled {
        return Some(reasoning.clone());
    }
    if disabled {
        let no_disable = model.to_ascii_lowercase().starts_with("openai/")
            && !capabilities::codex_supported_efforts(model).contains(&"none");
        if caps.mandatory || no_disable {
            return None;
        }
        return Some(reasoning.clone());
    }
    let Some(effort) = effort else {
        return Some(reasoning.clone());
    };
    let Some(supported) = &caps.supported_efforts else {
        return Some(reasoning.clone());
    };
    if supported.is_empty() {
        return Some(reasoning.clone());
    }
    let supported_refs: Vec<&str> = supported.iter().map(String::as_str).collect();
    let clamped = clamp(Some(&effort), &supported_refs, &[])?.to_ascii_lowercase();
    Some(ReasoningRequest {
        enabled: reasoning.enabled,
        effort: Some(clamped),
    })
}

/// Resolve whether a route accepts the nested `reasoning` extra-body payload (upstream
/// `_supports_reasoning_extra_body` static portion; live OpenRouter/Nous catalogs are injected).
pub fn supports_reasoning_extra_body(ctx: &ProviderRequestContext<'_>) -> bool {
    if let Some(value) = ctx.supports_reasoning {
        return value;
    }
    let host = host_of(ctx.base_url);
    if host_matches(&host, "nousresearch.com") || host_matches(&host, "ai-gateway.vercel.sh") {
        return true;
    }
    let profile = resolve_profile_name(ctx.provider, ctx.base_url);
    match profile.as_deref() {
        Some("lmstudio") => ctx.lmstudio_reasoning_options.is_some_and(|options| {
            options.iter().any(|option| {
                let value = option.trim().to_ascii_lowercase();
                !value.is_empty() && value != "off"
            })
        }),
        Some("ollama-cloud") => ctx.ollama_supports_thinking.unwrap_or(false),
        Some("openrouter") => {
            if let Some(caps) = ctx.openrouter_capabilities {
                return caps.supports_reasoning == Some(true);
            }
            let model = ctx.model.trim().to_ascii_lowercase();
            const PREFIXES: [&str; 9] = [
                "deepseek/",
                "anthropic/",
                "openai/",
                "x-ai/",
                "google/gemini-2",
                "google/gemma-4",
                "qwen/qwen3",
                "tencent/hy",
                "xiaomi/",
            ];
            PREFIXES.iter().any(|prefix| model.starts_with(prefix))
        }
        _ => false,
    }
}

fn apply_openrouter_extra_body(ctx: &ProviderRequestContext<'_>, plan: &mut ProviderRequestPlan) {
    let model = ctx.model;
    let pin = openrouter_pin(model);
    let mut preferences = ctx.provider_preferences.and_then(Value::as_object).cloned();
    if let Some((base, tags)) = pin {
        let has_only = preferences
            .as_ref()
            .and_then(|prefs| prefs.get("only"))
            .is_some();
        if !(base == model && has_only) {
            let prefs = preferences.get_or_insert_with(Map::new);
            prefs.insert(
                "only".to_owned(),
                Value::Array(
                    tags.iter()
                        .map(|tag| Value::String((*tag).to_owned()))
                        .collect(),
                ),
            );
        }
    }
    if let Some(prefs) = preferences
        && !prefs.is_empty()
    {
        plan.extra_body
            .insert("provider".to_owned(), Value::Object(prefs));
    }
    if model == "openrouter/pareto-code"
        && let Some(score) = ctx.openrouter_min_coding_score
    {
        let score = score.as_f64().or_else(|| {
            score
                .as_str()
                .and_then(|text| text.trim().parse::<f64>().ok())
        });
        if let Some(score) = score
            && (0.0..=1.0).contains(&score)
        {
            plan.extra_body.insert(
                "plugins".to_owned(),
                json!([{"id": "pareto-router", "min_coding_score": score}]),
            );
        }
    }
    if let Some(session_id) = ctx.session_id.filter(|value| !value.trim().is_empty()) {
        let scope = crate::custom::affinity_key_from_session(session_id);
        if !scope.is_empty() {
            plan.extra_body
                .insert("session_id".to_owned(), Value::String(scope));
        }
    }
}

fn openrouter_extras(ctx: &ProviderRequestContext<'_>, plan: &mut ProviderRequestPlan) {
    apply_openrouter_extra_body(ctx, plan);
    if let Some((base, _)) = openrouter_pin(ctx.model)
        && base != ctx.model
    {
        plan.top_level
            .insert("model".to_owned(), Value::String(base.to_owned()));
    }
    if plan.supports_reasoning {
        if anthropic_reasoning_mandatory(ctx.model) {
            if let Some(reasoning) = plan.reasoning.as_ref()
                && !reasoning.is_disabled()
            {
                let effort = reasoning.effort_lower();
                if let Some(effort) = effort
                    && effort != "none"
                {
                    // Mandatory Anthropic models ignore reasoning.effort; OpenRouter maps top-level
                    // verbosity onto Anthropic output_config.effort.
                    plan.top_level
                        .insert("verbosity".to_owned(), Value::String(effort));
                }
            }
        } else if let Some(reasoning) = plan.reasoning.as_ref() {
            if let Some(clamped) =
                clamp_openrouter_to_catalog(reasoning, ctx.model, ctx.openrouter_capabilities)
            {
                let mut object = Map::new();
                if clamped.is_disabled() {
                    object.insert("enabled".to_owned(), Value::Bool(false));
                } else {
                    object.insert("enabled".to_owned(), Value::Bool(true));
                    if let Some(effort) = clamped.effort() {
                        object.insert("effort".to_owned(), Value::String(effort.to_owned()));
                    }
                }
                plan.extra_body
                    .insert("reasoning".to_owned(), Value::Object(object));
            }
        } else {
            plan.extra_body.insert(
                "reasoning".to_owned(),
                json!({"enabled": true, "effort": "medium"}),
            );
        }
    }
    let mut grok_scope = ctx
        .session_id
        .filter(|value| !value.trim().is_empty())
        .map(crate::custom::affinity_key_from_session);
    if let Some(scope) = ctx.cache_scope_id
        && scope.contains("::")
    {
        grok_scope = Some(scope.to_owned());
    }
    if let Some(scope) = grok_scope.filter(|scope| !scope.is_empty())
        && GROK_MODEL_PREFIXES
            .iter()
            .any(|prefix| ctx.model.to_ascii_lowercase().starts_with(prefix))
    {
        plan.headers.push(("x-grok-conv-id".to_owned(), scope));
    }
}

fn nous_extras(ctx: &ProviderRequestContext<'_>, plan: &mut ProviderRequestPlan) {
    let mut tags = vec![
        "product=hermes-agent".to_owned(),
        format!("client=hermes-client-v{}", env!("CARGO_PKG_VERSION")),
    ];
    if let Some(session) = ctx.session_id.filter(|value| !value.trim().is_empty()) {
        tags.push(format!("conversation={session}"));
        let sticky = crate::custom::affinity_key_from_session(session);
        if !sticky.is_empty() {
            plan.extra_body
                .insert("session_id".to_owned(), Value::String(sticky));
        }
    }
    plan.extra_body.insert("tags".to_owned(), json!(tags));
    if !plan.supports_reasoning {
        return;
    }
    match plan.reasoning.clone() {
        None => {
            plan.extra_body.insert(
                "reasoning".to_owned(),
                json!({"enabled": true, "effort": "medium"}),
            );
        }
        Some(reasoning) if reasoning.is_disabled() => {
            let cannot_disable = match ctx.nous_capabilities {
                None => true,
                Some(caps) => caps.supports_reasoning != Some(true) || caps.mandatory,
            };
            if !cannot_disable {
                plan.extra_body.insert(
                    "reasoning".to_owned(),
                    serialized_reasoning(&reasoning, None),
                );
            }
        }
        Some(reasoning) => {
            plan.extra_body.insert(
                "reasoning".to_owned(),
                serialized_reasoning(&reasoning, None),
            );
        }
    }
}

fn build_profile_extras(ctx: &ProviderRequestContext<'_>, plan: &mut ProviderRequestPlan) {
    let profile = plan.profile.clone().unwrap_or_default();
    let model = ctx.model;
    let reasoning = plan.reasoning.as_ref();
    match profile.as_str() {
        "" => {
            // Legacy/profile-less route: preserve the port's historical top-level effort shape.
            if let Some(reasoning) = reasoning {
                if reasoning.is_disabled() {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("none"));
                } else if let Some(effort) = reasoning.effort() {
                    let clamped = clamp(Some(effort), OPENAI_COMPAT_WIRE_EFFORTS, &[])
                        .unwrap_or_else(|| effort.to_owned());
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), Value::String(clamped));
                }
            }
        }
        "deepseek" => {
            let (extra, top) = deepseek_extras(reasoning, model);
            plan.extra_body.extend(extra);
            plan.top_level.extend(top);
        }
        "commandcode" | "commandcode-anthropic" => {
            if let Some(submodel) = model
                .trim()
                .strip_prefix("deepseek/")
                .or_else(|| model.trim().strip_prefix("DeepSeek/"))
            {
                let (extra, top) = deepseek_extras(reasoning, submodel);
                plan.extra_body.extend(extra);
                plan.top_level.extend(top);
            }
        }
        "tencent-tokenhub" => {
            if let Some(reasoning) = reasoning
                && !reasoning.is_disabled()
            {
                let effort = reasoning.requested_effort();
                let clamped = capabilities::tokenhub_effort(effort.as_deref());
                plan.top_level
                    .insert("reasoning_effort".to_owned(), Value::String(clamped));
            }
        }
        "lmstudio" => match ctx.lmstudio_reasoning_options {
            None => {
                // Auxiliary/unprobed calls keep the generic nested reasoning shape.
                if let Some(reasoning) = reasoning {
                    if reasoning.is_disabled() {
                        plan.extra_body
                            .insert("reasoning".to_owned(), json!({"enabled": false}));
                    } else {
                        let effort = reasoning.effort().unwrap_or("medium");
                        plan.extra_body.insert(
                            "reasoning".to_owned(),
                            json!({"enabled": true, "effort": effort}),
                        );
                    }
                }
            }
            Some(options) => {
                if !plan.supports_reasoning {
                    return;
                }
                let effort = capabilities::resolve_lmstudio_effort(
                    reasoning
                        .map(ReasoningRequest::is_disabled)
                        .map(|disabled| !disabled),
                    reasoning.and_then(ReasoningRequest::effort),
                    Some(options),
                );
                if let Some(effort) = effort {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), Value::String(effort));
                }
            }
        },
        "custom" => {
            if let Some(num_ctx) = ctx.ollama_num_ctx.filter(|value| *value > 0) {
                plan.extra_body
                    .insert("options".to_owned(), json!({"num_ctx": num_ctx}));
            }
            if let Some(reasoning) = reasoning {
                let effort = reasoning.effort_lower();
                let disabled = reasoning.is_disabled() || effort.as_deref() == Some("none");
                if disabled {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("none"));
                    if looks_like_ollama_endpoint(ctx.base_url) {
                        plan.extra_body
                            .insert("think".to_owned(), Value::Bool(false));
                    }
                } else if let Some(effort) = effort.filter(|value| !value.is_empty()) {
                    let host = host_of(ctx.base_url);
                    if host_matches(&host, "api.groq.com") {
                        plan.top_level
                            .insert("reasoning_effort".to_owned(), json!("default"));
                    } else {
                        let clamped =
                            clamp(Some(&effort), OPENAI_COMPAT_WIRE_EFFORTS, &[]).unwrap_or(effort);
                        plan.top_level
                            .insert("reasoning_effort".to_owned(), Value::String(clamped));
                    }
                }
            }
        }
        "fireworks" => {
            if let Some(reasoning) = reasoning {
                if reasoning.is_disabled() {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("none"));
                } else if let Some(effort) = reasoning.effort() {
                    plan.top_level.insert(
                        "reasoning_effort".to_owned(),
                        Value::String(effort.to_owned()),
                    );
                }
            }
        }
        "deepinfra" => {
            if let Some(reasoning) = reasoning {
                if reasoning.is_disabled() {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("none"));
                } else {
                    let effort = reasoning.requested_effort();
                    let clamped = clamp(effort.as_deref(), OPENAI_COMPAT_WIRE_EFFORTS, &[]);
                    if let Some(clamped) = clamped
                        && OPENAI_COMPAT_WIRE_EFFORTS.contains(&clamped.as_str())
                    {
                        plan.top_level
                            .insert("reasoning_effort".to_owned(), Value::String(clamped));
                    }
                }
            }
        }
        "kimi-coding" | "kimi-coding-cn" => {
            let (mut extra, top) =
                reasoning_toggle(reasoning, KIMI_K3_EFFORTS, KIMI_K3_OVERRIDES, false);
            let keep_all = model.to_ascii_lowercase().contains("k2");
            if keep_all
                && let Some(thinking) = extra.get_mut("thinking")
                && thinking.get("type").and_then(Value::as_str) == Some("enabled")
            {
                thinking["keep"] = json!("all");
            }
            plan.extra_body.extend(extra);
            plan.top_level.extend(top);
        }
        "alibaba"
        | "alibaba-cn"
        | "alibaba-coding-plan"
        | "alibaba-coding-plan-cn"
        | "alibaba-token-plan"
        | "alibaba-token-plan-cn" => {
            plan.extra_body.extend(dashscope_preserve_thinking(model));
        }
        "actual" => {
            if let Some(reasoning) = reasoning {
                let effort = reasoning.effort_lower().unwrap_or_default();
                if !reasoning.is_disabled() && effort == "none" {
                    plan.extra_body
                        .insert("thinking".to_owned(), json!({"type": "disabled"}));
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("none"));
                } else {
                    let (extra, top) =
                        reasoning_toggle(Some(reasoning), ACTUAL_RELAY_EFFORTS, &[], true);
                    plan.extra_body.extend(extra);
                    plan.top_level.extend(top);
                }
            }
        }
        "ai-gateway" => {
            if !plan.supports_reasoning {
                return;
            }
            if let Some(reasoning) = reasoning {
                plan.extra_body.insert(
                    "reasoning".to_owned(),
                    serialized_reasoning(reasoning, None),
                );
            } else {
                plan.extra_body.insert(
                    "reasoning".to_owned(),
                    json!({"enabled": true, "effort": "medium"}),
                );
            }
        }
        "openrouter" => openrouter_extras(ctx, plan),
        "nous" => nous_extras(ctx, plan),
        "ollama-cloud" => {
            if !plan.supports_reasoning {
                return;
            }
            let Some(reasoning) = reasoning else {
                return;
            };
            let effort = reasoning.effort_lower();
            if reasoning.is_disabled() || effort.as_deref() == Some("none") {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), json!("none"));
                return;
            }
            let Some(effort) = effort.filter(|value| !value.is_empty()) else {
                return;
            };
            let clamped = clamp(Some(&effort), OLLAMA_CLOUD_EFFORTS, OLLAMA_CLOUD_OVERRIDES);
            if let Some(clamped) = clamped
                && OLLAMA_CLOUD_EFFORTS.contains(&clamped.as_str())
            {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), Value::String(clamped));
            }
        }
        "opencode-zen" => {
            if flat_model(model) == "x-preview-f-free"
                && let Some(reasoning) = reasoning
            {
                let effort = reasoning.requested_effort();
                let requested = if effort.as_deref() == Some("none") {
                    None
                } else {
                    effort.as_deref()
                };
                let clamped = clamp(requested, OX_ALPHA_EFFORTS, OX_ALPHA_OVERRIDES);
                if let Some(clamped) = clamped
                    && OX_ALPHA_EFFORTS.contains(&clamped.as_str())
                {
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), Value::String(clamped));
                }
            }
        }
        "opencode-go" => {
            let bare = flat_model(model);
            if bare.contains("glm-5.2") || bare.contains("glm-5-2") || bare.contains("glm-5p2") {
                let effort = reasoning.and_then(ReasoningRequest::requested_effort);
                if !matches!(effort.as_deref(), None | Some("none")) {
                    let clamped = clamp(effort.as_deref(), GLM52_EFFORTS, GLM52_OVERRIDES);
                    let value = clamped
                        .filter(|value| GLM52_EFFORTS.contains(&value.as_str()))
                        .unwrap_or_else(|| "high".to_owned());
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), Value::String(value));
                }
            } else if bare.starts_with("kimi-k2") {
                if let Some(reasoning) = reasoning {
                    let (extra, top) =
                        reasoning_toggle(Some(reasoning), KIMI_K2_EFFORTS, &[], false);
                    plan.extra_body.extend(extra);
                    plan.top_level.extend(top);
                }
            } else if capabilities::opencode_deepseek_supports_thinking(model) {
                let (extra, top) =
                    reasoning_toggle(reasoning, DEEPSEEK_V4_EFFORTS, DEEPSEEK_V4_OVERRIDES, false);
                plan.extra_body.extend(extra);
                plan.top_level.extend(top);
            }
        }
        "minimax" | "minimax-cn" => {
            let is_m3 = matches!(
                model.trim().to_ascii_lowercase().as_str(),
                "minimax-m3" | "minimax/minimax-m3"
            );
            if minimax_global_openai_url(ctx.base_url) && is_m3 {
                plan.extra_body
                    .insert("reasoning_split".to_owned(), Value::Bool(true));
                if reasoning.is_some_and(ReasoningRequest::is_disabled) {
                    plan.extra_body
                        .insert("thinking".to_owned(), json!({"type": "disabled"}));
                } else if reasoning.is_some() {
                    plan.extra_body
                        .insert("thinking".to_owned(), json!({"type": "adaptive"}));
                }
            }
        }
        "nebius-token-factory" => {
            const MARKERS: [&str; 8] = [
                "deepseek-r1",
                "deepseek-v4",
                "deepseek-reasoner",
                "gpt-oss",
                "glm-5",
                "kimi-k2",
                "minimax-m2",
                "qwen3",
            ];
            let name = flat_model(model);
            if !plan.supports_reasoning && !MARKERS.iter().any(|marker| name.contains(marker)) {
                return;
            }
            let rc = reasoning.cloned().unwrap_or_default();
            let effort = rc
                .effort_lower()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "medium".to_owned());
            if rc.is_disabled() || matches!(effort.as_str(), "none" | "off" | "disabled") {
                return;
            }
            let clamped =
                clamp(Some(&effort), NEBIUS_EFFORTS, &[]).unwrap_or_else(|| "medium".to_owned());
            plan.top_level
                .insert("reasoning_effort".to_owned(), Value::String(clamped));
        }
        "meta-ai" => {
            let mapped = match reasoning {
                Some(r) if r.is_disabled() || r.effort_lower().as_deref() == Some("none") => {
                    "minimal".to_owned()
                }
                Some(r) => clamp(r.effort(), META_AI_EFFORTS, &[])
                    .filter(|value| META_AI_EFFORTS.contains(&value.as_str()))
                    .unwrap_or_else(|| "medium".to_owned()),
                None => "medium".to_owned(),
            };
            plan.top_level
                .insert("reasoning_effort".to_owned(), Value::String(mapped));
        }
        "qwen-oauth" => {
            plan.extra_body
                .insert("vl_high_resolution_images".to_owned(), Value::Bool(true));
            if let Some(metadata) = ctx.qwen_session_metadata {
                plan.top_level
                    .insert("metadata".to_owned(), metadata.clone());
            }
        }
        "upstage" => {
            let m = model.trim().to_ascii_lowercase();
            let denied = regex_denied(&m);
            if denied {
                return;
            }
            let Some(reasoning) = reasoning else {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), json!("medium"));
                return;
            };
            if reasoning.is_disabled() {
                return;
            }
            let effort = reasoning.effort_lower().unwrap_or_default();
            if effort.is_empty() {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), json!("medium"));
                return;
            }
            if effort == "minimal" {
                return;
            }
            let mapped = clamp(Some(&effort), SOLAR_EFFORTS, &[]);
            if let Some(mapped) = mapped
                && SOLAR_EFFORTS.contains(&mapped.as_str())
            {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), Value::String(mapped));
            } else if !EFFORT_LADDER.contains(&effort.as_str()) {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), json!("high"));
            }
        }
        "zai" => {
            let is_53 = capabilities::glm_has_token(model, GLM_5_3_TOKENS);
            let is_52 = capabilities::glm_has_token(model, GLM_5_2_TOKENS) || is_53;
            if !is_glm_thinking_capable(model) && !is_52 {
                return;
            }
            if let Some(reasoning) = reasoning {
                let mut enabled = !reasoning.is_disabled();
                if !enabled && is_53 {
                    enabled = true;
                    plan.top_level
                        .insert("reasoning_effort".to_owned(), json!("low"));
                }
                plan.extra_body.insert(
                    "thinking".to_owned(),
                    if enabled {
                        json!({"type": "enabled", "clear_thinking": false})
                    } else {
                        json!({"type": "disabled"})
                    },
                );
            }
            if is_52 && let Some(effort) = zai_effort(reasoning, model) {
                plan.top_level
                    .insert("reasoning_effort".to_owned(), Value::String(effort));
            }
        }
        _ => {}
    }
}

fn regex_denied(model: &str) -> bool {
    if model.contains("syn-pro") {
        return true;
    }
    let Some(index) = model.find("solar-mini") else {
        return false;
    };
    let rest = &model[index + "solar-mini".len()..];
    rest.is_empty()
        || rest
            .chars()
            .next()
            .is_some_and(|ch| matches!(ch, '-' | ':' | '.' | '@'))
}

fn normalize_qwen_parts(content: &[Value]) -> Option<Vec<Value>> {
    let mut parts = Vec::new();
    let mut changed = false;
    for part in content {
        match part {
            Value::String(text) => {
                parts.push(json!({"type": "text", "text": text}));
                changed = true;
            }
            Value::Object(object) => {
                if object.get("image_url").is_some_and(Value::is_object) {
                    changed = true;
                }
                parts.push(part.clone());
            }
            _ => changed = true,
        }
    }
    (!parts.is_empty() && changed).then_some(parts)
}

/// Provider message preprocessing (`QwenProfile.prepare_messages`): normalize content to
/// list-of-dicts and inject ephemeral `cache_control` on the first system message.
pub fn prepare_messages(provider: Option<&str>, base_url: &str, messages: &mut [Value]) {
    if resolve_profile_name(provider, base_url).as_deref() != Some("qwen-oauth") {
        return;
    }
    let mut system_idx = None;
    for (idx, message) in messages.iter_mut().enumerate() {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if system_idx.is_none() && object.get("role").and_then(Value::as_str) == Some("system") {
            system_idx = Some(idx);
        }
        match object.get("content").cloned() {
            Some(Value::String(text)) => {
                object.insert(
                    "content".to_owned(),
                    json!([{"type": "text", "text": text}]),
                );
            }
            Some(Value::Array(parts)) => {
                if let Some(normalized) = normalize_qwen_parts(&parts) {
                    object.insert("content".to_owned(), Value::Array(normalized));
                }
            }
            _ => {}
        }
    }
    let Some(idx) = system_idx else {
        return;
    };
    let Some(object) = messages.get_mut(idx).and_then(Value::as_object_mut) else {
        return;
    };
    let Some(Value::Array(parts)) = object.get("content") else {
        return;
    };
    if parts.is_empty() || !parts.last().is_some_and(Value::is_object) {
        return;
    }
    let mut updated = parts.clone();
    if let Some(Value::Object(last)) = updated.last_mut() {
        last.insert("cache_control".to_owned(), json!({"type": "ephemeral"}));
    }
    object.insert("content".to_owned(), Value::Array(updated));
}

/// Build the complete request policy plan for a chat-completions request.
pub fn build_request_plan(ctx: &ProviderRequestContext<'_>) -> ProviderRequestPlan {
    let profile = resolve_profile_name(ctx.provider, ctx.base_url);
    let supports_reasoning = supports_reasoning_extra_body(ctx);
    let mut reasoning = ctx.reasoning.cloned();
    if reasoning.is_none()
        && !ctx.is_auxiliary
        && let Some(name) = profile.as_deref()
    {
        reasoning = profile_default_reasoning(name, ctx.provider, ctx.model);
    }
    let mut plan = ProviderRequestPlan {
        profile,
        extra_body: Map::new(),
        top_level: Map::new(),
        headers: Vec::new(),
        reasoning,
        supports_reasoning,
    };
    build_profile_extras(ctx, &mut plan);
    plan
}

fn declared_for_profile(
    profile: &str,
    model: &str,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
) -> Option<Vec<String>> {
    match profile {
        "actual" => Some(
            ACTUAL_RELAY_EFFORTS
                .iter()
                .map(|level| (*level).to_owned())
                .collect(),
        ),
        "custom" => Some(
            OPENAI_COMPAT_WIRE_EFFORTS
                .iter()
                .map(|level| (*level).to_owned())
                .collect(),
        ),
        "router" => {
            let model = model.trim();
            if let Some(map) = router_efforts {
                return map.get(model).cloned();
            }
            router_supported_efforts(model)
        }
        _ => None,
    }
}

/// Profile-declared reasoning-effort vocabulary (host first, then named provider), mirroring
/// upstream `_profile_declared_efforts`.
pub fn declared_efforts(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
) -> Option<Vec<String>> {
    let named = resolve_profile_name(provider, base_url);
    if !base_url.trim().is_empty()
        && let Some(host_name) = host_profile_name(base_url)
        && Some(host_name.as_str()) != named.as_deref()
        && let Some(declared) = declared_for_profile(&host_name, model, router_efforts)
    {
        return Some(declared);
    }
    let named = named?;
    declared_for_profile(&named, model, router_efforts)
}

// ── Router catalog efforts ──────────────────────────────────────────────────

/// Model id → accepted Router effort levels (`[]` means the model takes no reasoning field).
pub type RouterEffortMap = BTreeMap<String, Vec<String>>;

struct RouterEffortStore {
    efforts: RwLock<Option<RouterEffortMap>>,
    disk_checked: Mutex<BTreeSet<PathBuf>>,
}

/// Upstream router plugin's disk mirror lives under `<profile>/cache/router_catalog.json`; the
/// pinned source references this TTL for background warm scheduling. Mirrors are read on cold
/// process starts and rewritten whenever the live `/v1/models` listing is seeded.
const ROUTER_CATALOG_DISK_TTL_SECONDS: f64 = 24.0 * 3600.0;

static ROUTER_EFFORTS: OnceLock<RouterEffortStore> = OnceLock::new();

fn router_store() -> &'static RouterEffortStore {
    ROUTER_EFFORTS.get_or_init(|| RouterEffortStore {
        efforts: RwLock::new(None),
        disk_checked: Mutex::new(BTreeSet::new()),
    })
}

pub fn router_catalog_disk_path(profile_root: &Path) -> PathBuf {
    profile_root.join("cache").join("router_catalog.json")
}

fn save_router_disk(profile_root: &Path, efforts: &RouterEffortMap, now: f64) {
    if !profile_root.is_dir() {
        return;
    }
    let path = router_catalog_disk_path(profile_root);
    let Some(dir) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let payload = json!({"ts": now, "efforts": efforts});
    let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) else {
        return;
    };
    let write = (|| -> std::io::Result<()> {
        serde_json::to_writer(&mut file, &payload)?;
        file.write_all(b"\n")?;
        Ok(())
    })();
    if write.is_err() {
        return;
    }
    let _ = file.persist(&path);
}

/// Read the per-profile router catalog effort mirror. Entries older than the TTL are still
/// returned (matching upstream's stale-while-revalidate read) but carry their age for callers.
fn load_router_disk_with_age(profile_root: &Path, now: f64) -> Option<(RouterEffortMap, f64)> {
    let path = router_catalog_disk_path(profile_root);
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let efforts = data.get("efforts")?.as_object()?;
    if efforts.is_empty() {
        return None;
    }
    let mut parsed = RouterEffortMap::new();
    for (model, levels) in efforts {
        let Some(levels) = levels.as_array() else {
            continue;
        };
        parsed.insert(
            model.clone(),
            levels
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        );
    }
    if parsed.is_empty() {
        return None;
    }
    let ts = data.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
    let age = if ts > 0.0 {
        (now - ts).max(0.0)
    } else {
        ROUTER_CATALOG_DISK_TTL_SECONDS
    };
    Some((parsed, age))
}

/// Public read of the per-profile router effort mirror (no memory cache mutation).
pub fn load_router_catalog_disk(profile_root: &Path, now: f64) -> Option<RouterEffortMap> {
    load_router_disk_with_age(profile_root, now).map(|(map, _age)| map)
}

/// Parse a Router `/v1/models` `data` array into the efforts map (`None` when unusable).
pub fn parse_router_efforts(items: &[Value]) -> Option<RouterEffortMap> {
    let mut efforts_by_id = BTreeMap::new();
    for item in items {
        let Some(mid) = item.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if mid.is_empty() {
            continue;
        }
        let Some(reasoning) = item
            .get("router")
            .and_then(|value| value.get("capabilities"))
            .and_then(|value| value.get("reasoning"))
            .filter(|value| value.is_object())
        else {
            continue;
        };
        if reasoning.get("supported").and_then(Value::as_bool) == Some(false) {
            efforts_by_id.insert(mid.to_owned(), Vec::new());
            continue;
        }
        let mut levels = Vec::new();
        if let Some(values) = reasoning.get("efforts").and_then(Value::as_array) {
            for entry in values {
                let Some(value) = entry.get("value").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if !value.is_empty() && !levels.contains(&value.to_owned()) {
                    levels.push(value.to_owned());
                }
            }
        }
        // Ladder-unknown levels are dropped; an all-unknown vocabulary stays unknown.
        levels.retain(|level| EFFORT_LADDER.contains(&level.as_str()));
        if !levels.is_empty() {
            efforts_by_id.insert(mid.to_owned(), levels);
        }
    }
    (!efforts_by_id.is_empty()).then_some(efforts_by_id)
}

/// Parse either a bare `data` array or a `/v1/models` object `{data: [...]}`.
pub fn parse_router_models_payload(payload: &Value) -> Option<RouterEffortMap> {
    let items = if let Some(items) = payload.as_array() {
        items
    } else {
        payload.get("data")?.as_array()?
    };
    parse_router_efforts(items)
}

/// Seed the in-memory Router catalog cache from a `/v1/models` payload (`seed_router_efforts`),
/// writing the per-profile disk mirror when an active profile root is bound.
pub fn seed_router_efforts(payload: &Value) -> Option<RouterEffortMap> {
    let parsed = parse_router_models_payload(payload)?;
    seed_router_memory(parsed.clone());
    if let Some(root) = hermes_config::credentials::active_root() {
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        save_router_disk(&root, &parsed, now);
    }
    Some(parsed)
}

/// Seed memory and the explicit profile's disk mirror from a `/v1/models` payload.
pub fn seed_router_efforts_for_profile(
    profile_root: &Path,
    payload: &Value,
) -> Option<RouterEffortMap> {
    let parsed = parse_router_models_payload(payload)?;
    seed_router_memory(parsed.clone());
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    save_router_disk(profile_root, &parsed, now);
    Some(parsed)
}

fn seed_router_memory(parsed: RouterEffortMap) {
    *router_store()
        .efforts
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(parsed);
}

/// Seed from an explicit map (tests / cached catalog).
pub fn set_router_efforts(efforts: RouterEffortMap) {
    seed_router_memory(efforts);
}

pub fn clear_router_efforts() {
    *router_store()
        .efforts
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    router_store()
        .disk_checked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

pub fn router_efforts_snapshot() -> Option<RouterEffortMap> {
    router_store()
        .efforts
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn load_router_disk_once_for_active_root() {
    let Some(root) = hermes_config::credentials::active_root() else {
        return;
    };
    let unchecked = router_store()
        .disk_checked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(root.clone());
    if !unchecked {
        return;
    }
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    if let Some((parsed, _age)) = load_router_disk_with_age(&root, now) {
        let mut efforts = router_store()
            .efforts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if efforts.is_none() {
            *efforts = Some(parsed);
        }
    }
}

pub fn router_supported_efforts(model: &str) -> Option<Vec<String>> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    if router_efforts_snapshot().is_none() {
        load_router_disk_once_for_active_root();
    }
    router_efforts_snapshot().and_then(|map| map.get(model).cloned())
}

// ── Headers and small route hooks ───────────────────────────────────────────

fn user_agent(product: &str) -> String {
    format!("{product}/{}", env!("CARGO_PKG_VERSION"))
}

fn attribution_headers(ua_product: &str) -> Vec<(String, String)> {
    vec![
        ("HTTP-Referer".to_owned(), REFERER.to_owned()),
        ("X-Title".to_owned(), TITLE.to_owned()),
        ("User-Agent".to_owned(), user_agent(ua_product)),
    ]
}

fn openrouter_headers() -> Vec<(String, String)> {
    vec![
        ("HTTP-Referer".to_owned(), REFERER.to_owned()),
        ("X-Title".to_owned(), TITLE.to_owned()),
        (
            "X-OpenRouter-Categories".to_owned(),
            "productivity,cli-agent".to_owned(),
        ),
    ]
}

fn qwen_portal_headers() -> Vec<(String, String)> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    let ua = format!("QwenCode/0.14.1 ({os}; {arch})");
    vec![
        ("User-Agent".to_owned(), ua.clone()),
        ("X-DashScope-CacheControl".to_owned(), "enable".to_owned()),
        ("X-DashScope-UserAgent".to_owned(), ua),
        ("X-DashScope-AuthType".to_owned(), "qwen-oauth".to_owned()),
    ]
}

fn push_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    if let Some((_, existing)) = headers
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        *existing = value;
    } else {
        headers.push((name.to_owned(), value));
    }
}

/// Apply the route's fixed/omitted temperature policy to an auxiliary request `extra_body`:
/// strip `temperature` for routes that ignore/reject sampling, or replace it with a fixed value.
pub fn apply_temperature_policy(
    extra_body: &mut Value,
    provider: Option<&str>,
    base_url: &str,
    model: &str,
) {
    let Some(object) = extra_body.as_object_mut() else {
        return;
    };
    if !object.contains_key("temperature") {
        return;
    }
    match crate::route_settings::fixed_temperature(provider, base_url, model) {
        crate::route_settings::TemperaturePolicy::Default => {}
        crate::route_settings::TemperaturePolicy::Omit => {
            object.remove("temperature");
        }
        crate::route_settings::TemperaturePolicy::Fixed(value) => {
            object.insert("temperature".to_owned(), json!(value));
        }
    }
}

/// Static client headers for a provider/host (upstream `default_headers`, host route defaults and
/// `client_headers` hooks). User `model.default_headers` and custom `extra_headers` merge over
/// these later.
pub fn default_headers(provider: Option<&str>, base_url: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let profile = resolve_profile_name(provider, base_url);
    match profile.as_deref() {
        Some("openrouter") => headers.extend(openrouter_headers()),
        Some("ai-gateway") => {
            headers.push(("HTTP-Referer".to_owned(), REFERER.to_owned()));
            headers.push(("X-Title".to_owned(), TITLE.to_owned()));
        }
        Some("fireworks") => headers.extend(attribution_headers("HermesAgent")),
        Some("gmi") => headers.push(("User-Agent".to_owned(), user_agent("HermesAgent"))),
        Some("kimi-coding" | "kimi-coding-cn") => {
            headers.extend(attribution_headers("HermesAgent"));
            headers.push(("Accept-Encoding".to_owned(), "gzip".to_owned()));
        }
        Some("opencode-zen" | "opencode-go") => {
            headers.extend(attribution_headers("HermesAgent"));
        }
        Some("router" | "xai" | "xai-oauth") => {
            headers.push(("User-Agent".to_owned(), user_agent("Hermes-Agent")));
        }
        _ => {}
    }

    let host = host_of(base_url);
    if host_matches(&host, "openrouter.ai") {
        for (name, value) in openrouter_headers() {
            push_header(&mut headers, &name, value);
        }
    } else if host_matches(&host, "ai-gateway.vercel.sh") {
        for (name, value) in attribution_headers("HermesAgent") {
            push_header(&mut headers, &name, value);
        }
    } else if host_matches(&host, "integrate.api.nvidia.com") {
        push_header(
            &mut headers,
            "X-BILLING-INVOKE-ORIGIN",
            "HermesAgent".to_owned(),
        );
    } else if host_matches(&host, "api.routermint.com") {
        push_header(&mut headers, "User-Agent", user_agent("HermesAgent"));
    } else if host_matches(&host, "api.kimi.com") {
        for (name, value) in attribution_headers("HermesAgent") {
            push_header(&mut headers, &name, value);
        }
    } else if host_matches(&host, "portal.qwen.ai") {
        for (name, value) in qwen_portal_headers() {
            push_header(&mut headers, &name, value);
        }
    } else if host_matches(&host, "x.ai") {
        push_header(&mut headers, "User-Agent", user_agent("Hermes-Agent"));
    }
    headers
}

/// `client_headers` route hook (`ProviderProfile.client_headers`): endpoint-specific client
/// headers; the static profile defaults cover the bundled profiles.
pub fn client_headers(
    provider: Option<&str>,
    base_url: &str,
    _api_key: &str,
    _has_images: bool,
) -> Vec<(String, String)> {
    default_headers(provider, base_url)
}

/// `request_headers` route hook (per-request attribution/affinity headers).
pub fn request_headers(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
    _user_initiated: bool,
    session_scope: Option<&str>,
) -> Vec<(String, String)> {
    let profile = resolve_profile_name(provider, base_url);
    let mut headers = Vec::new();
    if profile.as_deref() == Some("openrouter")
        && let Some(scope) = session_scope.filter(|scope| !scope.trim().is_empty())
        && GROK_MODEL_PREFIXES
            .iter()
            .any(|prefix| model.to_ascii_lowercase().starts_with(prefix))
    {
        headers.push((
            "x-grok-conv-id".to_owned(),
            crate::custom::affinity_key_from_session(scope),
        ));
    }
    headers
}

/// Upstream `model_forces_max_completion_tokens`: OpenAI chat families that reject `max_tokens`.
pub fn model_forces_max_completion_tokens(model: &str) -> bool {
    let name = model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned();
    name.starts_with("gpt-4o")
        || name.starts_with("gpt-4.1")
        || name.starts_with("gpt-5")
        || name.starts_with("o1")
        || name.starts_with("o3")
        || name.starts_with("o4")
}

fn is_azure_openai_url(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    host.ends_with(".openai.azure.com")
        || host.ends_with(".azure.com") && host.contains("openai")
        || host == "openai.azure.com"
}

/// `max_tokens_param` route hook + core heuristic: returns the parameter name for a cap.
pub fn max_tokens_param(
    provider: Option<&str>,
    base_url: &str,
    model: &str,
) -> Option<&'static str> {
    let profile = resolve_profile_name(provider, base_url);
    if matches!(
        profile.as_deref(),
        Some("openai" | "openai-api" | "openai-codex" | "azure-foundry")
    ) || is_azure_openai_url(base_url)
        || model_forces_max_completion_tokens(model)
    {
        Some("max_completion_tokens")
    } else {
        None
    }
}

/// Metadata attached to a trace event / API mode helpers (kept here so callers do not need the
/// upstream api-mode enum strings scattered around).
pub fn api_mode_name(mode: ApiMode) -> &'static str {
    mode.wire_name()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context<'a>(
        provider: &'a str,
        base_url: &'a str,
        model: &'a str,
    ) -> ProviderRequestContext<'a> {
        ProviderRequestContext::new(Some(provider), base_url, model)
    }

    #[test]
    fn deepseek_v4_always_sends_thinking_and_clamps_effort() {
        let mut ctx = context("deepseek", "https://api.deepseek.com/v1", "deepseek-v4-pro");
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "enabled"}));
        assert!(plan.top_level.is_empty());

        let reasoning = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
        ctx.reasoning = Some(&reasoning);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "enabled"}));
        assert_eq!(plan.top_level["reasoning_effort"], "max");

        let disabled = ReasoningRequest::from_parts(Some(true), Some("NONE"));
        ctx.reasoning = Some(&disabled);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "disabled"}));
        assert!(plan.top_level.is_empty());

        let v3 = context(
            "deepseek",
            "https://api.deepseek.com/v1",
            "deepseek-v3-0324",
        );
        let mut v3 = v3;
        v3.reasoning = Some(&reasoning);
        let plan = build_request_plan(&v3);
        assert!(plan.extra_body.is_empty());
        assert!(plan.top_level.is_empty());
    }

    #[test]
    fn commandcode_delegates_deepseek_prefix_only() {
        let reasoning = ReasoningRequest::from_parts(Some(false), None);
        let mut ctx = context(
            "commandcode",
            "https://api.commandcode.ai/provider/v1",
            "deepseek/deepseek-v4-flash",
        );
        ctx.reasoning = Some(&reasoning);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "disabled"}));

        let other = ReasoningRequest::from_parts(Some(true), Some("high"));
        let mut ctx = context(
            "commandcode",
            "https://api.commandcode.ai/provider/v1",
            "Qwen/Qwen3.7-Max",
        );
        ctx.reasoning = Some(&other);
        let plan = build_request_plan(&ctx);
        assert!(plan.extra_body.is_empty() && plan.top_level.is_empty());
    }

    #[test]
    fn lmstudio_probe_gate_and_clamp() {
        let options = vec!["off".to_owned(), "low".to_owned(), "high".to_owned()];
        let mut ctx = context("lmstudio", "http://127.0.0.1:1234/v1", "local-model");
        ctx.lmstudio_reasoning_options = Some(&options);
        let effort = ReasoningRequest::from_parts(Some(true), Some("max"));
        ctx.reasoning = Some(&effort);
        let plan = build_request_plan(&ctx);
        assert!(plan.supports_reasoning);
        // max clamps to xhigh, which this model does not publish -> omit the field.
        assert!(plan.top_level.is_empty());

        let options = vec![
            "off".to_owned(),
            "low".to_owned(),
            "high".to_owned(),
            "xhigh".to_owned(),
        ];
        ctx.lmstudio_reasoning_options = Some(&options);
        let plan = build_request_plan(&ctx);
        assert!(plan.supports_reasoning);
        assert_eq!(plan.top_level["reasoning_effort"], "xhigh");

        // Off-only/empty options have no reasoning capability.
        let off_only = vec!["off".to_owned()];
        ctx.lmstudio_reasoning_options = Some(&off_only);
        let plan = build_request_plan(&ctx);
        assert!(!plan.supports_reasoning);
        assert!(plan.top_level.is_empty());

        // No probe (auxiliary) keeps the generic nested reasoning shape.
        ctx.lmstudio_reasoning_options = None;
        let plan = build_request_plan(&ctx);
        assert_eq!(
            plan.extra_body["reasoning"],
            json!({"enabled": true, "effort": "max"})
        );
        assert!(plan.top_level.is_empty());
    }

    #[test]
    fn tokenhub_defaults_to_high_and_omits_when_disabled() {
        let mut ctx = context(
            "tencent-tokenhub",
            "https://tokenhub.tencentmaas.com/v1",
            "hy4-preview",
        );
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "high");
        let low = ReasoningRequest::from_parts(Some(true), Some("low"));
        ctx.reasoning = Some(&low);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "low");
        let xhigh = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
        ctx.reasoning = Some(&xhigh);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "high");
        let off = ReasoningRequest::from_parts(Some(false), None);
        ctx.reasoning = Some(&off);
        let plan = build_request_plan(&ctx);
        assert!(plan.top_level.is_empty());
        // Host-based legacy route without a provider name too.
        let plan = build_request_plan(&ProviderRequestContext::new(
            None,
            "https://tokenhub.tencentmaas.com/v1",
            "hy4-preview",
        ));
        assert_eq!(plan.profile.as_deref(), Some("tencent-tokenhub"));
        assert_eq!(plan.top_level["reasoning_effort"], "high");
    }

    #[test]
    fn custom_profile_defaults_medium_ollama_think_and_groq_default() {
        let mut ctx = context("custom", "http://127.0.0.1:8080/v1", "kimi-k3");
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "medium");

        let off = ReasoningRequest::from_parts(Some(true), Some("none"));
        ctx = context("custom", "http://127.0.0.1:11434/v1", "qwen3");
        ctx.reasoning = Some(&off);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "none");
        assert_eq!(plan.extra_body["think"], false);
        assert!(!plan.extra_body.contains_key("reasoning"));

        let on = ReasoningRequest::from_parts(Some(true), Some("high"));
        ctx = context("custom", "https://api.groq.com/openai/v1", "qwen/qwen3.6");
        ctx.reasoning = Some(&on);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "default");
        assert!(!plan.extra_body.contains_key("think"));
    }

    #[test]
    fn kimi_deepseek_fireworks_deepinfra_meta_ollama_actual_behave() {
        let k3 = ReasoningRequest::from_parts(Some(true), Some("medium"));
        let mut ctx = context("kimi-coding", "https://api.moonshot.ai/v1", "kimi-k3");
        ctx.reasoning = Some(&k3);
        let plan = build_request_plan(&ctx);
        assert_eq!(plan.top_level["reasoning_effort"], "high");
        assert!(!plan.extra_body.contains_key("thinking"));

        let plan = build_request_plan(&context("kimi-coding", "https://api.moonshot.ai/v1", "k3"));
        assert_eq!(plan.extra_body["thinking"], json!({"type": "enabled"}));
        assert!(plan.top_level.is_empty());

        let k2 = context("kimi-coding", "https://api.moonshot.ai/v1", "kimi-k2.6");
        let mut k2 = k2;
        let enabled = ReasoningRequest::from_parts(Some(true), None);
        k2.reasoning = Some(&enabled);
        let plan = build_request_plan(&k2);
        assert_eq!(
            plan.extra_body["thinking"],
            json!({"type": "enabled", "keep": "all"})
        );

        let mut fireworks = context("fireworks", "https://api.fireworks.ai/inference/v1", "m");
        let off = ReasoningRequest::from_parts(Some(false), None);
        fireworks.reasoning = Some(&off);
        assert_eq!(
            build_request_plan(&fireworks).top_level["reasoning_effort"],
            "none"
        );

        let mut deepinfra = context("deepinfra", "https://api.deepinfra.com/v1/openai", "m");
        let ultra = ReasoningRequest::from_parts(Some(true), Some("ultra"));
        deepinfra.reasoning = Some(&ultra);
        assert_eq!(
            build_request_plan(&deepinfra).top_level["reasoning_effort"],
            "max"
        );

        let meta = context("meta-ai", "https://api.meta.ai/v1", "muse-spark-1.2");
        assert_eq!(
            build_request_plan(&meta).top_level["reasoning_effort"],
            "medium"
        );
        let mut meta = context("meta-ai", "https://api.meta.ai/v1", "muse-spark-1.2");
        let max = ReasoningRequest::from_parts(Some(true), Some("max"));
        meta.reasoning = Some(&max);
        assert_eq!(
            build_request_plan(&meta).top_level["reasoning_effort"],
            "xhigh"
        );
        let mut meta = context("meta-ai", "https://api.meta.ai/v1", "muse-spark-1.2");
        meta.reasoning = Some(&off);
        assert_eq!(
            build_request_plan(&meta).top_level["reasoning_effort"],
            "minimal"
        );

        let mut ollama = context(
            "ollama-cloud",
            "https://ollama.com/v1",
            "deepseek-v4-pro:cloud",
        );
        ollama.supports_reasoning = Some(true);
        let xhigh = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
        ollama.reasoning = Some(&xhigh);
        assert_eq!(
            build_request_plan(&ollama).top_level["reasoning_effort"],
            "max"
        );
        let mut ollama_off = context("ollama-cloud", "https://ollama.com/v1", "m");
        ollama_off.supports_reasoning = Some(true);
        ollama_off.reasoning = Some(&off);
        assert_eq!(
            build_request_plan(&ollama_off).top_level["reasoning_effort"],
            "none"
        );

        let mut actual = context("actual", "https://api.actual.inc/v1", "m");
        let none = ReasoningRequest::from_parts(Some(true), Some("none"));
        actual.reasoning = Some(&none);
        let plan = build_request_plan(&actual);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "disabled"}));
        assert_eq!(plan.top_level["reasoning_effort"], "none");
        actual.reasoning = Some(&off);
        let plan = build_request_plan(&actual);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "disabled"}));
        assert!(plan.top_level.is_empty());
    }

    #[test]
    fn opencode_zai_upstage_nous_gateway_minimax_behavior() {
        let mut zen = context(
            "opencode-zen",
            "https://opencode.ai/zen/v1",
            "x-preview-f-free",
        );
        let xhigh = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
        zen.reasoning = Some(&xhigh);
        assert_eq!(
            build_request_plan(&zen).top_level["reasoning_effort"],
            "max"
        );
        let medium = ReasoningRequest::from_parts(Some(true), Some("medium"));
        zen.reasoning = Some(&medium);
        assert_eq!(
            build_request_plan(&zen).top_level["reasoning_effort"],
            "low"
        );
        let off = ReasoningRequest::from_parts(Some(false), None);
        zen.reasoning = Some(&off);
        assert!(build_request_plan(&zen).top_level.is_empty());

        let high = ReasoningRequest::from_parts(Some(true), Some("high"));
        let mut go = context(
            "opencode-go",
            "https://opencode.ai/zen/go/v1",
            "deepseek/deepseek-v4-pro",
        );
        go.reasoning = Some(&high);
        let plan = build_request_plan(&go);
        assert_eq!(plan.top_level["reasoning_effort"], "high");
        assert!(!plan.extra_body.contains_key("thinking"));
        let mut go = context("opencode-go", "https://opencode.ai/zen/go/v1", "kimi-k2.6");
        go.reasoning = Some(&high);
        let plan = build_request_plan(&go);
        assert_eq!(plan.top_level["reasoning_effort"], "high");
        assert!(!plan.extra_body.contains_key("thinking"));
        let mut go = context("opencode-go", "https://opencode.ai/zen/go/v1", "glm-5p2");
        let xhigh = ReasoningRequest::from_parts(Some(true), Some("xhigh"));
        go.reasoning = Some(&xhigh);
        assert_eq!(build_request_plan(&go).top_level["reasoning_effort"], "max");

        let mut zai = context("zai", "https://api.z.ai/api/paas/v4", "glm-5.3");
        let medium = ReasoningRequest::from_parts(Some(true), Some("medium"));
        zai.reasoning = Some(&medium);
        let plan = build_request_plan(&zai);
        assert_eq!(
            plan.extra_body["thinking"],
            json!({"type": "enabled", "clear_thinking": false})
        );
        assert_eq!(plan.top_level["reasoning_effort"], "medium");
        zai.reasoning = Some(&off);
        let plan = build_request_plan(&zai);
        assert_eq!(
            plan.extra_body["thinking"],
            json!({"type": "enabled", "clear_thinking": false})
        );
        assert_eq!(plan.top_level["reasoning_effort"], "low");

        let mut solar = context("upstage", "https://api.upstage.ai/v1", "solar-pro3");
        assert_eq!(
            build_request_plan(&solar).top_level["reasoning_effort"],
            "medium"
        );
        let hyperthink = ReasoningRequest::from_parts(Some(true), Some("hyperthink"));
        solar.reasoning = Some(&hyperthink);
        assert_eq!(
            build_request_plan(&solar).top_level["reasoning_effort"],
            "high"
        );
        let solar_mini = context("upstage", "https://api.upstage.ai/v1", "solar-mini-250422");
        assert!(build_request_plan(&solar_mini).top_level.is_empty());

        let mut nous = context(
            "nous",
            "https://nousresearch.com/v1",
            "deepseek/deepseek-v4-pro",
        );
        assert_eq!(
            build_request_plan(&nous).extra_body["reasoning"],
            json!({"enabled": true, "effort": "medium"})
        );
        assert!(
            build_request_plan(&nous).extra_body["tags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tag| tag.as_str().unwrap().starts_with("client=hermes-client-v"))
        );
        nous.reasoning = Some(&off);
        assert!(
            !build_request_plan(&nous)
                .extra_body
                .contains_key("reasoning")
        );
        let optional_caps = capabilities::ReasoningCapabilities {
            supports_reasoning: Some(true),
            supported_efforts: None,
            mandatory: false,
        };
        let mut nous_optional = context("nous", "https://nousresearch.com/v1", "optional");
        nous_optional.reasoning = Some(&off);
        nous_optional.nous_capabilities = Some(&optional_caps);
        assert_eq!(
            build_request_plan(&nous_optional).extra_body["reasoning"],
            json!({"enabled": false})
        );

        let mut gateway = context("ai-gateway", "https://ai-gateway.vercel.sh/v1", "m");
        let high = ReasoningRequest::from_parts(Some(true), Some("high"));
        gateway.reasoning = Some(&high);
        assert_eq!(
            build_request_plan(&gateway).extra_body["reasoning"],
            json!({"enabled": true, "effort": "high"})
        );

        let mut minimax = context("minimax", "https://api.minimax.io/v1", "MiniMax-M3");
        minimax.reasoning = Some(&high);
        let plan = build_request_plan(&minimax);
        assert_eq!(plan.extra_body["reasoning_split"], true);
        assert_eq!(plan.extra_body["thinking"], json!({"type": "adaptive"}));
    }

    #[test]
    fn openrouter_shapes_reasoning_speed_pins_and_grok_header() {
        let mandatory = context(
            "openrouter",
            "https://openrouter.ai/api/v1",
            "anthropic/claude-fable-5",
        );
        let mut mandatory = mandatory;
        let high = ReasoningRequest::from_parts(Some(true), Some("high"));
        mandatory.reasoning = Some(&high);
        let plan = build_request_plan(&mandatory);
        assert_eq!(plan.top_level["verbosity"], "high");
        assert!(!plan.extra_body.contains_key("reasoning"));

        let mut optional = context(
            "openrouter",
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-v4",
        );
        optional.reasoning = Some(&high);
        optional.session_id = Some("sess-abc123");
        let plan = build_request_plan(&optional);
        assert_eq!(
            plan.extra_body["reasoning"],
            json!({"enabled": true, "effort": "high"})
        );
        assert_eq!(plan.extra_body["session_id"], "sess-abc123");

        let mut grok = context("openrouter", "https://openrouter.ai/api/v1", "x-ai/grok-4");
        grok.session_id = Some("cron_job42_20260801_090000");
        let plan = build_request_plan(&grok);
        assert_eq!(
            plan.headers,
            [("x-grok-conv-id".to_owned(), "cron_job42".to_owned())]
        );

        let mut slug = context(
            "openrouter",
            "https://openrouter.ai/api/v1",
            "openai/gpt-6-astra-fast",
        );
        slug.session_id = None;
        let plan = build_request_plan(&slug);
        assert_eq!(plan.top_level["model"], "openai/gpt-6-astra");
        assert_eq!(
            plan.extra_body["provider"],
            json!({"only": ["openai/fast"]})
        );

        let mut pareto = context(
            "openrouter",
            "https://openrouter.ai/api/v1",
            "openrouter/pareto-code",
        );
        let score = json!("0.65");
        pareto.openrouter_min_coding_score = Some(&score);
        let plan = build_request_plan(&pareto);
        assert_eq!(
            plan.extra_body["plugins"],
            json!([{"id": "pareto-router", "min_coding_score": 0.65}])
        );
    }

    #[test]
    fn declared_vocabularies_and_router_catalog_parse_clamp() {
        clear_router_efforts();
        let payload = json!({"data": [
            {"id": "grok-4.6", "router": {"capabilities": {"reasoning": {
                "supported": true,
                "efforts": [{"value": "minimal"}, {"value": "low"}, {"value": "high"}, {"value": "hyperthink"}]
            }}}},
            {"id": "gpt-4.1-mini", "router": {"capabilities": {"reasoning": {"supported": false, "efforts": []}}}},
            {"id": "alien", "router": {"capabilities": {"reasoning": {
                "supported": true, "efforts": [{"value": "hyperthink"}]
            }}}},
            {"id": "bare"}
        ]});
        let parsed = seed_router_efforts(&payload).unwrap();
        assert_eq!(
            parsed.get("grok-4.6").unwrap(),
            &vec!["minimal".to_owned(), "low".to_owned(), "high".to_owned()]
        );
        assert_eq!(parsed.get("gpt-4.1-mini").unwrap(), &Vec::<String>::new());
        assert!(!parsed.contains_key("alien"));
        assert!(!parsed.contains_key("bare"));
        assert_eq!(
            router_supported_efforts("grok-4.6").unwrap(),
            vec!["minimal", "low", "high"]
        );
        assert_eq!(
            declared_efforts(None, "https://api.router.com/v1", "grok-4.6", None).unwrap(),
            vec!["minimal", "low", "high"]
        );
        assert_eq!(
            declared_efforts(None, "https://api.router.com/v1", "gpt-4.1-mini", None).unwrap(),
            Vec::<String>::new()
        );
        assert!(declared_efforts(None, "https://api.router.com/v1", "unknown", None).is_none());
        // Host profile wins over a named custom provider at its host.
        assert_eq!(
            declared_efforts(
                Some("custom:my-proxy"),
                "https://api.router.com/v1",
                "grok-4.6",
                None
            )
            .unwrap(),
            vec!["minimal", "low", "high"]
        );
        // Custom relays declare the widest OpenAI-compatible wire set; actual its relay set.
        assert_eq!(
            declared_efforts(Some("custom:relay"), "https://relay.example/v1", "m", None).unwrap(),
            OPENAI_COMPAT_WIRE_EFFORTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            declared_efforts(Some("actual"), "https://api.actual.inc/v1", "m", None).unwrap(),
            ACTUAL_RELAY_EFFORTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>()
        );

        // Per-profile disk mirror writes on seed and reads back on a cold cache; a dead or
        // missing profile home is skipped instead of recreated.
        let dir = tempfile::tempdir().unwrap();
        let disk_payload = json!({"data": [
            {"id": "disk-model", "router": {"capabilities": {"reasoning": {
                "supported": true, "efforts": [{"value": "low"}, {"value": "high"}]
            }}}}
        ]});
        assert!(seed_router_efforts_for_profile(dir.path(), &disk_payload).is_some());
        assert!(router_catalog_disk_path(dir.path()).is_file());
        let disk = load_router_catalog_disk(dir.path(), 0.0).unwrap();
        assert_eq!(
            disk.get("disk-model").unwrap(),
            &vec!["low".to_owned(), "high".to_owned()]
        );
        let missing = dir.path().join("gone");
        let _ = seed_router_efforts_for_profile(&missing, &disk_payload);
        assert!(!missing.exists());
        clear_router_efforts();
        assert!(router_supported_efforts("grok-4.6").is_none());
    }

    #[test]
    fn default_headers_match_profile_and_host_routes() {
        let headers = default_headers(Some("openrouter"), "http://127.0.0.1:1/v1");
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "HTTP-Referer" && v == REFERER)
        );
        assert!(headers.iter().any(|(k, v)| k == "X-Title" && v == TITLE));
        assert!(headers.iter().any(|(k, _)| k == "X-OpenRouter-Categories"));

        let fireworks = default_headers(Some("fireworks"), "http://127.0.0.1:1/v1");
        assert!(
            fireworks
                .iter()
                .any(|(k, v)| k == "User-Agent" && v.starts_with("HermesAgent/"))
        );
        let kimi = default_headers(Some("kimi-coding"), "http://127.0.0.1:1/v1");
        assert!(
            kimi.iter()
                .any(|(k, v)| k == "Accept-Encoding" && v == "gzip")
        );
        let nvidia = default_headers(Some("nvidia"), "https://integrate.api.nvidia.com/v1");
        assert!(
            nvidia
                .iter()
                .any(|(k, v)| k == "X-BILLING-INVOKE-ORIGIN" && v == "HermesAgent")
        );
        let xai = default_headers(Some("xai"), "https://api.x.ai/v1");
        assert!(
            xai.iter()
                .any(|(k, v)| k == "User-Agent" && v.starts_with("Hermes-Agent/"))
        );
        let generic = default_headers(Some("custom"), "http://127.0.0.1:1/v1");
        assert!(generic.is_empty());
    }

    #[test]
    fn max_tokens_helper_matches_upstream_families_and_hosts() {
        for model in [
            "gpt-5",
            "gpt-4o",
            "gpt-4.1",
            "o1",
            "o3",
            "openai/gpt-5.4",
            "openai/o3-mini",
        ] {
            assert!(model_forces_max_completion_tokens(model), "{model}");
        }
        for model in [
            "gpt-3.5-turbo",
            "gpt-4",
            "claude-3-opus",
            "",
            "local-gpt-5-clone",
        ] {
            assert!(!model_forces_max_completion_tokens(model), "{model}");
        }
        assert_eq!(
            max_tokens_param(
                Some("azure-foundry"),
                "https://x.openai.azure.com/openai/v1",
                "mistral-large"
            ),
            Some("max_completion_tokens")
        );
        assert_eq!(
            max_tokens_param(
                Some("openrouter"),
                "https://openrouter.ai/api/v1",
                "openai/gpt-4.1"
            ),
            Some("max_completion_tokens")
        );
        assert_eq!(
            max_tokens_param(Some("custom"), "http://127.0.0.1:8080/v1", "my-local"),
            None
        );
    }

    #[test]
    fn plan_apply_merges_extra_and_top_level_with_model_rewrite() {
        let mut body = json!({"model": "original", "messages": []});
        let mut plan = ProviderRequestPlan::default();
        plan.extra_body
            .insert("thinking".to_owned(), json!({"type": "enabled"}));
        plan.top_level
            .insert("model".to_owned(), json!("rewritten"));
        plan.top_level
            .insert("reasoning_effort".to_owned(), json!("high"));
        plan.apply_to_body(&mut body);
        assert_eq!(body["model"], "rewritten");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["messages"], json!([]));
    }
    #[test]
    fn qwen_prepare_messages_normalizes_parts_and_marks_system_cache() {
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": ["hello", {"image_url": {"url": "x"}}, 7]}),
            json!({"role": "assistant", "content": "plain"}),
        ];
        prepare_messages(
            Some("qwen-oauth"),
            "https://portal.qwen.ai/v1",
            &mut messages,
        );
        assert_eq!(
            messages[0]["content"],
            json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}])
        );
        assert_eq!(
            messages[1]["content"],
            json!([{"type": "text", "text": "hello"}, {"image_url": {"url": "x"}}])
        );
        assert_eq!(
            messages[2]["content"],
            json!([{"type": "text", "text": "plain"}])
        );
        let mut untouched = vec![json!({"role": "system", "content": "sys"})];
        prepare_messages(
            Some("deepseek"),
            "https://api.deepseek.com/v1",
            &mut untouched,
        );
        assert_eq!(untouched[0]["content"], "sys");
    }
}
