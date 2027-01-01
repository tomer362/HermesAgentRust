//! Route/model-gated fast-mode service-tier resolution (`hermes_cli/models.py`
//! `model_supports_fast_mode` / `resolve_fast_mode_overrides`).
//!
//! ACP and profile `agent.service_tier` words (`normal`, `fast`, `auto`, `cold`,
//! `ultrafast`) are resolved to the provider wire value (`priority` / `ultrafast`) only
//! for the models and first-party endpoints upstream accepts. Unsupported routes clear
//! the tier instead of sending parameters that would be rejected or mis-billed.

use crate::capabilities;
use crate::catalog;
use crate::context_lengths;

/// Canonical user-facing tier choices for a route (empty when fast mode is unsupported).
pub fn service_tier_choices(model: &str, provider: &str) -> Vec<&'static str> {
    if !model_supports_fast_mode(model, provider) {
        return Vec::new();
    }
    let mut choices = vec!["normal", "fast", "auto", "cold"];
    if resolve_request_service_tier("ultrafast", model, provider, None).is_some() {
        choices.push("ultrafast");
    }
    choices
}

/// Whether `model` on `provider` exposes any fast-mode tier at all.
pub fn model_supports_fast_mode(model: &str, provider: &str) -> bool {
    if capabilities::is_anthropic_fast_mode_model(model) {
        return provider_matches(provider, &["anthropic"]);
    }
    if capabilities::is_grok_46_family(model) {
        return provider_matches(provider, &["xai"]);
    }
    if catalog::is_openai_fast_model(model) {
        return provider_matches(provider, &["openai", "openai-api", "openai-codex"]);
    }
    false
}

/// Resolve one tier word or profile tier into the provider wire override.
///
/// `normal`/unset and unsupported routes return `None` (no override). `auto`/`cold`
/// bounded windows are represented by their fast override; the caller applies the
/// per-turn window policy where it has turn history.
pub fn resolve_request_service_tier(
    tier: &str,
    model: &str,
    provider: &str,
    base_url: Option<&str>,
) -> Option<&'static str> {
    let canonical = hermes_config::model::parse_service_tier(tier)?;
    match canonical {
        "priority" | "auto" | "cold" => {
            if model_supports_fast_mode(model, provider) && route_allows(model, provider, base_url)
            {
                Some("priority")
            } else {
                None
            }
        }
        "ultrafast" => {
            if catalog::is_openai_fast_model(model)
                && catalog::model_supports_ultrafast(model)
                && route_allows(model, provider, base_url)
            {
                Some("ultrafast")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn provider_matches(provider: &str, allowed: &[&str]) -> bool {
    let raw = provider.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return true;
    }
    let normalized = catalog::normalize_provider(&raw);
    allowed
        .iter()
        .any(|candidate| *candidate == raw || *candidate == normalized)
}

fn host_of(base_url: &str) -> Option<String> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return None;
    }
    let (_, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
        .split(':')
        .next()
        .unwrap_or("");
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn route_allows(model: &str, provider: &str, base_url: Option<&str>) -> bool {
    let host = base_url.and_then(host_of);
    let host_ok = |allowed: &[&str]| host.as_deref().is_none_or(|host| allowed.contains(&host));
    if capabilities::is_anthropic_fast_mode_model(model) {
        return provider_matches(provider, &["anthropic"]) && host_ok(&["api.anthropic.com"]);
    }
    if capabilities::is_grok_46_family(model) {
        return provider_matches(provider, &["xai"]) && host_ok(&["api.x.ai"]);
    }
    if !provider_matches(provider, &["openai", "openai-api", "openai-codex"]) {
        return false;
    }
    match host.as_deref() {
        None => true,
        Some("api.openai.com") => true,
        Some("chatgpt.com") => provider_matches(provider, &["openai-codex"]),
        Some("us.api.openai.com") => true,
        Some("eu.api.openai.com") => eu_region_allows(model),
        Some(_) => false,
    }
}

fn bare_model(model: &str) -> String {
    let stripped = context_lengths::strip_codex_context_variant_suffix(model);
    let lower = stripped.trim().to_ascii_lowercase();
    lower
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_owned()
}

fn eu_region_allows(model: &str) -> bool {
    matches!(
        bare_model(model).as_str(),
        "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6.1-sol" | "gpt-6.1-terra" | "gpt-6-luna"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_openai_anthropic_and_xai_fast_tiers_with_route_gating() {
        assert_eq!(
            resolve_request_service_tier(
                "fast",
                "gpt-6.1-sol",
                "openai",
                Some("https://api.openai.com/v1")
            ),
            Some("priority")
        );
        assert_eq!(
            resolve_request_service_tier(
                "ultrafast",
                "gpt-6.1-sol",
                "openai",
                Some("https://api.openai.com/v1")
            ),
            Some("ultrafast")
        );
        assert_eq!(
            resolve_request_service_tier("normal", "gpt-6.1-sol", "openai", None),
            None
        );
        assert_eq!(
            resolve_request_service_tier(
                "fast",
                "claude-opus-4-8",
                "anthropic",
                Some("https://api.anthropic.com")
            ),
            Some("priority")
        );
        assert_eq!(
            resolve_request_service_tier("ultrafast", "claude-opus-4-8", "anthropic", None),
            None
        );
        assert_eq!(
            resolve_request_service_tier("fast", "grok-4.6", "xai", Some("https://api.x.ai/v1")),
            Some("priority")
        );
        // Proxies and custom endpoints receive no tier parameter.
        assert_eq!(
            resolve_request_service_tier("fast", "gpt-6.1-sol", "openrouter", None),
            None
        );
        assert_eq!(
            resolve_request_service_tier(
                "fast",
                "gpt-6.1-sol",
                "openai",
                Some("https://proxy.example/v1")
            ),
            None
        );
        // A regional EU host rejects models outside its documented Fast list.
        assert_eq!(
            resolve_request_service_tier(
                "fast",
                "gpt-5.4",
                "openai",
                Some("https://eu.api.openai.com/v1")
            ),
            None
        );
        assert_eq!(
            resolve_request_service_tier(
                "fast",
                "gpt-6.1-sol",
                "openai",
                Some("https://eu.api.openai.com/v1")
            ),
            Some("priority")
        );
    }

    #[test]
    fn exposes_choices_only_for_supported_routes_and_models() {
        assert_eq!(
            service_tier_choices("gpt-6.1-sol", "openai"),
            vec!["normal", "fast", "auto", "cold", "ultrafast"]
        );
        assert_eq!(
            service_tier_choices("claude-opus-4-8", "anthropic"),
            vec!["normal", "fast", "auto", "cold"]
        );
        assert!(service_tier_choices("gpt-6.1-sol", "fixture").is_empty());
        assert!(model_supports_fast_mode("gpt-6.1-sol", "openai"));
        assert!(model_supports_fast_mode("claude-opus-4-8", "anthropic"));
        assert!(model_supports_fast_mode("grok-4.6", "xai"));
        assert!(!model_supports_fast_mode("gpt-6.1-sol", "fixture"));
    }
}
