//! Prompt-cache policy shared by the Anthropic Messages adapter and the cache lifecycle.
//!
//! Mirrors the pure parts of upstream `agent/prompt_caching.py`: `auto_cache_ttl_for_source`,
//! `effective_cache_ttl`, `route_ttl_ceiling`, `_route_names`, `anthropic_prompt_cache_policy`,
//! `is_qwen_model`, and the stable-prefix registry from `agent/prompt_cache_boundary.py`.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use hermes_config::model::{CacheTtl, CacheTtlCeilings};
use hermes_config::providers::CustomProviders;

use crate::api_mode::ApiMode;

/// Session sources paced by a machine: `auto` keeps them on the cheaper 5m tier.
pub const MACHINE_PACED_SOURCES: &[&str] = &[
    "subagent",
    "cron",
    "oneshot",
    "webhook",
    "kanban",
    "api",
    "api_server",
    "tool",
    "batch",
    "curator",
    "a2a",
    "msgraph_webhook",
    "gateway_hygiene",
];

/// Alibaba-family providers: five-minute context cache, 1h tier rejected.
pub const ALIBABA_FAMILY_PROVIDERS: &[&str] =
    &["opencode", "opencode-go", "opencode-zen", "alibaba"];

/// 1h-tier allow-list: only routes wire-measured to retain a 1h marker.
pub const MEASURED_1H_PROVIDERS: &[&str] = &["opencode-go"];

/// Models measured to ignore the 1h tier on a measured 1h provider route.
pub const NO_1H_TIER_MODELS: &[&str] = &["minimax-m2.5"];

/// Seconds per tier name (Anthropic markers 5m/1h, OpenAI GPT-5.6+ options 30m/12h).
pub const TTL_SECONDS_5M: f64 = 300.0;
pub const TTL_SECONDS_30M: f64 = 1800.0;
pub const TTL_SECONDS_1H: f64 = 3600.0;
pub const TTL_SECONDS_12H: f64 = 43_200.0;

/// Whether `source` is paced by a machine rather than a person.
pub fn is_machine_paced_source(source: Option<&str>) -> bool {
    source
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .is_some_and(|source| MACHINE_PACED_SOURCES.contains(&source.as_str()))
}

/// `auto_cache_ttl_for_source`: `5m` for machine-paced sources, `1h` for everything a person types
/// into (including an unknown/blank source).
pub fn auto_cache_ttl_for_source(source: Option<&str>) -> CacheTtl {
    if is_machine_paced_source(source) {
        CacheTtl::FiveMinutes
    } else {
        CacheTtl::OneHour
    }
}

/// `auto_start_cache_ttl`: an `auto` session starts on 5m; a 1h choice is marked adaptive so it
/// can move to 1h once its 5m entry first expires.
pub fn auto_start_cache_ttl(source: Option<&str>) -> (CacheTtl, bool) {
    let resolved = auto_cache_ttl_for_source(source);
    if resolved == CacheTtl::OneHour {
        (CacheTtl::FiveMinutes, true)
    } else {
        (resolved, false)
    }
}

/// Whether `model` names a Qwen-family model.
pub fn is_qwen_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("qwen")
}

fn flat_model(model: &str) -> String {
    model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Canonical provider names a route answers to: the configured name, then the provider whose host
/// serves `base_url`, plus each profile's canonical `.name` (`_route_names`).
pub fn route_names(provider: Option<&str>, base_url: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut push = |candidate: Option<&str>| {
        if let Some(name) = candidate.map(str::trim).filter(|name| !name.is_empty()) {
            let lower = name.to_ascii_lowercase();
            if !names.contains(&lower) {
                names.push(lower);
            }
        }
    };
    let configured = provider.map(str::trim).filter(|name| !name.is_empty());
    let inferred = if base_url.is_empty() {
        None
    } else {
        crate::registry::infer_provider_from_url(base_url).map(|profile| profile.name)
    };
    for name in [configured, inferred].into_iter().flatten() {
        let normalized = hermes_config::providers::normalize_name(name);
        let profile = crate::registry::profile(&normalized)
            .or_else(|| crate::registry::route_profile(&normalized));
        push(Some(name));
        push(profile.map(|profile| profile.name));
    }
    names
}

fn catalog_route(provider: Option<&str>, base_url: &str) -> bool {
    route_names(provider, base_url).iter().any(|name| {
        crate::registry::profile(name)
            .is_some_and(crate::registry::prompt_cache_markers_from_catalog)
    })
}

/// Longest cache tier the route keeps, or `None` when it keeps whatever is asked for.
///
/// Config `prompt_caching.route_ttl_ceilings` wins; else the provider profile's
/// `prompt_cache_max_ttl`. A matching but invalid override suppresses the profile value.
pub fn route_ttl_ceiling(
    provider: Option<&str>,
    base_url: &str,
    ceilings: &CacheTtlCeilings,
) -> Option<CacheTtl> {
    let names = route_names(provider, base_url);
    for name in &names {
        if let Some(value) = ceilings.get(name) {
            return match value {
                Some(CacheTtl::FiveMinutes) => Some(CacheTtl::FiveMinutes),
                Some(CacheTtl::OneHour) => Some(CacheTtl::OneHour),
                _ => None,
            };
        }
    }
    for name in &names {
        if let Some(profile) = crate::registry::profile(name)
            && let Some(ceiling) = crate::registry::prompt_cache_max_ttl(profile)
        {
            match ceiling {
                "5m" => return Some(CacheTtl::FiveMinutes),
                "1h" => return Some(CacheTtl::OneHour),
                _ => {}
            }
        }
    }
    None
}

/// Clamp a requested cache tier to what the destination route supports
/// (`prompt_caching.effective_cache_ttl`).
pub fn effective_cache_ttl(
    ttl: CacheTtl,
    provider: Option<&str>,
    model: &str,
    base_url: &str,
    auto: bool,
    ceilings: &CacheTtlCeilings,
) -> CacheTtl {
    if ttl != CacheTtl::OneHour {
        return match ttl {
            CacheTtl::Disabled => CacheTtl::Disabled,
            _ => CacheTtl::FiveMinutes,
        };
    }
    let provider_lower = provider.unwrap_or("").trim().to_ascii_lowercase();
    if auto && provider_lower == "bedrock" {
        return CacheTtl::FiveMinutes;
    }
    let clamped = if MEASURED_1H_PROVIDERS.contains(&provider_lower.as_str()) {
        if NO_1H_TIER_MODELS.contains(&flat_model(model).as_str()) {
            CacheTtl::FiveMinutes
        } else {
            CacheTtl::OneHour
        }
    } else if catalog_route(provider, base_url) {
        CacheTtl::OneHour
    } else if is_qwen_model(model) || ALIBABA_FAMILY_PROVIDERS.contains(&provider_lower.as_str()) {
        CacheTtl::FiveMinutes
    } else {
        CacheTtl::OneHour
    };
    if clamped == CacheTtl::FiveMinutes
        || route_ttl_ceiling(provider, base_url, ceilings) == Some(CacheTtl::FiveMinutes)
    {
        CacheTtl::FiveMinutes
    } else {
        CacheTtl::OneHour
    }
}

/// A request destination's cache policy inputs.
#[derive(Clone, Copy)]
pub struct CachePolicyInput<'a> {
    pub setting: CacheTtl,
    /// True when the operator setting was `auto` (even after its adaptive start/upgrade).
    pub auto: bool,
    pub provider: Option<&'a str>,
    pub base_url: &'a str,
    pub model: &'a str,
    pub api_mode: ApiMode,
    pub route_ceilings: &'a CacheTtlCeilings,
    pub custom_providers: Option<&'a CustomProviders>,
}

/// Resolved per-request prompt-cache policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CachePolicyDecision {
    pub enabled: bool,
    pub native_layout: bool,
    pub direct_native_tool_cache: bool,
    pub ttl: CacheTtl,
}

impl CachePolicyDecision {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            native_layout: false,
            direct_native_tool_cache: false,
            ttl: CacheTtl::FiveMinutes,
        }
    }
}

fn model_is_minimax_m3(model: &str) -> bool {
    model.to_ascii_lowercase().contains("minimax-m3")
}

fn model_is_kimi_family(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("kimi") || model.contains("moonshot") || model.contains("moonshotai/")
}

/// Whether a LiteLLM route (whole delimited token in provider id or host) serves `provider`/`base_url`.
pub fn is_litellm_route(provider_lower: &str, base_url: &str) -> bool {
    let has_token = |value: &str, delimiters: &[char]| {
        value
            .split(|c: char| delimiters.contains(&c))
            .any(|token| token == "litellm")
    };
    has_token(provider_lower, &[':', '-', '_', '/'])
        || crate::registry::base_url_hostname(base_url)
            .is_some_and(|host| has_token(&host, &['.', '-']))
}

/// `anthropic_prompt_cache_policy`: decides whether cache markers apply and which layout they use.
pub fn resolve_cache_policy(input: CachePolicyInput<'_>) -> CachePolicyDecision {
    use ApiMode::{AnthropicMessages, ChatCompletions};
    use CacheTtl::Disabled;

    if input.setting == Disabled {
        return CachePolicyDecision::disabled();
    }
    let provider = input.provider.unwrap_or("").trim().to_ascii_lowercase();
    let model = input.model;
    let model_lower = model.to_ascii_lowercase();
    let host = crate::registry::base_url_hostname(input.base_url).unwrap_or_default();
    let is_claude = model_lower.contains("claude");
    let is_openrouter = host_matches(&host, "openrouter.ai");
    let is_nous_portal = host_matches(&host, "nousresearch.com");
    let is_anthropic_wire = input.api_mode == AnthropicMessages;
    let is_native_anthropic =
        is_anthropic_wire && (provider == "anthropic" || host == "api.anthropic.com");
    let is_minimax_route = matches!(provider.as_str(), "minimax" | "minimax-cn")
        || host_matches(&host, "api.minimax.io")
        || host_matches(&host, "api.minimaxi.com");
    let supports_cache_markers = matches!(input.api_mode, AnthropicMessages | ChatCompletions);
    let litellm_openai_wire = input.api_mode == ChatCompletions
        && is_claude
        && is_litellm_route(&provider, input.base_url);

    // Explicit per-model custom-provider capability (false included) wins over host/model guesses.
    if supports_cache_markers
        && (is_anthropic_wire || litellm_openai_wire || input.custom_providers.is_some())
        && let Some(custom) = input
            .custom_providers
            .and_then(|providers| providers.prompt_caching(model, input.base_url))
    {
        let enabled = custom;
        return finish(input, enabled, enabled && is_anthropic_wire);
    }
    // MiniMax-M3 uses server-side automatic prefix caching; checked before the native return.
    if is_anthropic_wire && is_minimax_route && model_is_minimax_m3(model) {
        return CachePolicyDecision::disabled();
    }
    if is_native_anthropic {
        return finish(input, true, true);
    }
    if input.api_mode == ChatCompletions && is_nous_portal && is_qwen_model(model) {
        return finish(input, true, false);
    }
    if is_anthropic_wire && is_claude {
        return finish(input, true, true);
    }
    if input.api_mode == ChatCompletions
        && (is_openrouter || is_nous_portal)
        && (is_claude || model_is_kimi_family(model))
    {
        return finish(input, true, false);
    }
    if litellm_openai_wire {
        return finish(input, true, false);
    }
    if is_anthropic_wire && is_minimax_route {
        return finish(input, true, true);
    }
    if provider == "moa" {
        return CachePolicyDecision::disabled();
    }
    if matches!(
        provider.as_str(),
        "opencode" | "opencode-go" | "opencode-zen" | "alibaba"
    ) && is_qwen_model(&model_lower)
        && input.api_mode == ChatCompletions
    {
        return finish(input, true, false);
    }
    CachePolicyDecision::disabled()
}

fn finish(input: CachePolicyInput<'_>, enabled: bool, native_layout: bool) -> CachePolicyDecision {
    if !enabled {
        return CachePolicyDecision::disabled();
    }
    let ttl = effective_cache_ttl(
        input.setting,
        input.provider,
        input.model,
        input.base_url,
        input.auto,
        input.route_ceilings,
    );
    let host = crate::registry::base_url_hostname(input.base_url).unwrap_or_default();
    CachePolicyDecision {
        enabled: true,
        native_layout,
        direct_native_tool_cache: input.api_mode == ApiMode::AnthropicMessages
            && host == "api.anthropic.com",
        ttl,
    }
}

// ── Builder-declared stable prefixes (`prompt_cache_boundary.py`) ─────────────────────────────

const MAX_PREFIX_ENTRIES: usize = 32;
const MAX_PREFIX_CHARS: usize = 4 * 1024 * 1024;

fn prefix_registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            prefixes: VecDeque::new(),
            total_chars: 0,
        })
    })
}

struct Registry {
    prefixes: VecDeque<String>,
    total_chars: usize,
}

impl Registry {
    fn touch(&mut self, prefix: &str) {
        if let Some(index) = self.prefixes.iter().position(|entry| entry == prefix) {
            let existing = self.prefixes.remove(index).unwrap_or_default();
            self.prefixes.push_back(existing);
        }
    }

    fn insert(&mut self, prefix: String) {
        if let Some(index) = self.prefixes.iter().position(|entry| entry == &prefix) {
            self.prefixes.remove(index);
            self.total_chars = self.total_chars.saturating_sub(prefix.len());
        }
        self.total_chars += prefix.len();
        self.prefixes.push_back(prefix);
        while self.prefixes.len() > MAX_PREFIX_ENTRIES {
            if let Some(old) = self.prefixes.pop_front() {
                self.total_chars = self.total_chars.saturating_sub(old.len());
            }
        }
        while self.prefixes.len() > 1 && self.total_chars > MAX_PREFIX_CHARS {
            if let Some(old) = self.prefixes.pop_front() {
                self.total_chars = self.total_chars.saturating_sub(old.len());
            }
        }
    }
}

fn lock_registry() -> std::sync::MutexGuard<'static, Registry> {
    prefix_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record `prefix` as the stable scaffold of a just-built message.
pub fn register_stable_prefix(prefix: &str) {
    if prefix.is_empty() {
        return;
    }
    lock_registry().insert(prefix.to_owned());
}

/// Longest registered proper prefix of `content` with a non-whitespace tail. A hit refreshes the
/// entry's LRU position.
pub fn find_stable_prefix(content: &str) -> Option<String> {
    let mut registry = lock_registry();
    let mut best: Option<String> = None;
    for prefix in &registry.prefixes {
        if content.starts_with(prefix)
            && !content[prefix.len()..].trim().is_empty()
            && best.as_ref().is_none_or(|best| prefix.len() > best.len())
        {
            best = Some(prefix.clone());
        }
    }
    if let Some(found) = &best {
        registry.touch(found);
    }
    best
}

#[cfg(test)]
static REGISTRY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn registry_test_lock() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Test-only reset of the process-local registry.
#[doc(hidden)]
pub fn clear_stable_prefixes() {
    let mut registry = lock_registry();
    registry.prefixes.clear();
    registry.total_chars = 0;
}

/// Seconds for a tier name (`5m`, `30m`, `1h`, `12h`).
pub fn ttl_seconds(tier: &str) -> Option<f64> {
    match tier {
        "5m" => Some(TTL_SECONDS_5M),
        "30m" => Some(TTL_SECONDS_30M),
        "1h" => Some(TTL_SECONDS_1H),
        "12h" => Some(TTL_SECONDS_12H),
        _ => None,
    }
}

/// The tier string used by the shared clock (`5m`/`1h`), `None` when caching is off.
pub fn ttl_tier(ttl: CacheTtl) -> Option<&'static str> {
    match ttl {
        CacheTtl::OneHour => Some("1h"),
        CacheTtl::FiveMinutes | CacheTtl::Auto => Some("5m"),
        CacheTtl::Disabled => None,
    }
}

/// Routes grouped in a map for tests.
pub fn ceiling_map(entries: &[(&str, Option<CacheTtl>)]) -> CacheTtlCeilings {
    entries
        .iter()
        .map(|(name, ttl)| ((*name).to_owned(), *ttl))
        .collect::<BTreeMap<_, _>>()
}

#[cfg(test)]
mod tests;
