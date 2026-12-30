//! Request-side reasoning controls for the generic Responses route, mirroring
//! `agent/transports/codex.py` `_resolve_reasoning` / `_reasoning_fields` and
//! `agent/reasoning_effort.py` at the pinned upstream commit.

use std::collections::BTreeMap;

use hermes_config::model::ReasoningConfig;
use reqwest::Url;
use serde_json::{Value, json};

use crate::capabilities;
use crate::request_policy;

use super::route;

const LADDER: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
const GPT56: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
const LEGACY: [&str; 5] = ["none", "low", "medium", "high", "xhigh"];
const ASTRA: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const XAI_GROK46: [&str; 4] = ["low", "medium", "high", "xhigh"];
const XAI_LEGACY: [&str; 3] = ["low", "medium", "high"];
const GROK_EFFORT_CAPABLE_PREFIXES: [&str; 5] = [
    "grok-3-mini",
    "grok-4.20-multi-agent",
    "grok-4.3",
    "grok-4.5",
    "grok-4.6",
];

fn bare(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    lower.rsplit('/').next().unwrap_or("").to_owned()
}

fn is_astra(model: &str) -> bool {
    matches!(bare(model).as_str(), "gpt-6-astra" | "gpt-6-astra-900k")
}

fn is_gpt62(bare: &str) -> bool {
    matches!(bare, "gpt-6.2-astra" | "gpt-6.2-sol")
}

fn host(base_url: &str) -> String {
    Url::parse(base_url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|h| h.trim_end_matches('.').to_lowercase())
        })
        .unwrap_or_default()
}

fn openai_origin(base_url: &str) -> bool {
    host(base_url) == "api.openai.com"
}

/// `openai_model_rejects_reasoning`: chat-era OpenAI ids that 400 on any
/// `reasoning` key.
fn rejects_reasoning(model: &str) -> bool {
    let name = bare(model);
    let name = name.strip_prefix("ft:").unwrap_or(&name);
    name.starts_with("gpt-3.5")
        || name.starts_with("chatgpt-")
        || name
            .strip_prefix("gpt-4")
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// `codex_supported_efforts`.
fn codex_supported(model: &str) -> &'static [&'static str] {
    let bare = bare(model);
    if is_astra(model) || is_gpt62(&bare) || bare.starts_with("gpt-6.1-sol") {
        &ASTRA
    } else if bare.contains("gpt-5.6")
        || bare.starts_with("gpt-6-sol")
        || bare.starts_with("gpt-6-luna")
        || matches!(
            bare.as_str(),
            "gpt-daybreak-blue-latest" | "gpt-daybreak-blue-latest-900k"
        )
    {
        &GPT56
    } else {
        &LEGACY
    }
}

/// `_codex_efforts_for_route` for a non-Codex-backend endpoint.
fn route_efforts(model: &str, base_url: &str) -> &'static [&'static str] {
    if openai_origin(base_url) && rejects_reasoning(model) {
        return &[];
    }
    let official = if is_gpt62(&bare(model)) {
        matches!(
            host(base_url).as_str(),
            "api.openai.com" | "us.api.openai.com" | "eu.api.openai.com"
        )
    } else {
        is_astra(model) && openai_origin(base_url)
    };
    if is_astra(model) && !official {
        return &LEGACY;
    }
    codex_supported(model)
}

/// `clamp_effort`: nearest weaker supported level, never escalating.
fn clamp(effort: &str, supported: &[&str]) -> String {
    let requested = effort.trim().to_lowercase();
    let supported: Vec<&str> = supported
        .iter()
        .copied()
        .filter(|level| LADDER.contains(level))
        .collect();
    if requested.is_empty() || supported.is_empty() || supported.contains(&requested.as_str()) {
        return effort.to_owned();
    }
    let Some(rank) = LADDER.iter().position(|level| *level == requested) else {
        return effort.to_owned();
    };
    let candidates: Vec<usize> = supported
        .iter()
        .filter(|level| **level != "none")
        .filter_map(|level| LADDER.iter().position(|l| l == level))
        .collect();
    let chosen = candidates
        .iter()
        .copied()
        .filter(|index| *index < rank)
        .max()
        .or_else(|| candidates.iter().copied().min());
    chosen.map_or_else(|| effort.to_owned(), |index| LADDER[index].to_owned())
}

fn is_grok_46_family(model: &str) -> bool {
    let name = model.trim().to_lowercase().replace('_', "-");
    let name = name.rsplit('/').next().unwrap_or("");
    name == "grok-4.6" || name.starts_with("grok-4.6-")
}

/// `grok_supports_reasoning_effort`: unlisted Grok models reason natively but 400 on the knob.
fn grok_supports_reasoning_effort(model: &str) -> bool {
    let name = model.trim().to_lowercase();
    let name = name.rsplit('/').next().unwrap_or("");
    !name.is_empty()
        && GROK_EFFORT_CAPABLE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn resolve_with_declared(
    _model: &str,
    _base_url: &str,
    config: Option<&ReasoningConfig>,
    declared: Option<Vec<String>>,
) -> Option<(Option<String>, bool)> {
    let declared = declared?;
    if declared.is_empty() {
        return Some((None, false));
    }
    let mut effort = "medium".to_owned();
    let mut enabled = true;
    match config {
        Some(ReasoningConfig::Disabled) => enabled = false,
        Some(ReasoningConfig::Effort(level)) => effort.clone_from(level),
        None => {}
    }
    if !enabled {
        let has_none = declared
            .iter()
            .any(|level| level.trim().eq_ignore_ascii_case("none"));
        return Some((has_none.then(|| "none".to_owned()), false));
    }
    let supported: Vec<&str> = declared.iter().map(String::as_str).collect();
    let clamped = capabilities::clamp_effort(Some(&effort), &supported, &[]).unwrap_or(effort);
    Some((Some(clamped), true))
}

fn resolve_with(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    is_xai: bool,
) -> (Option<String>, bool) {
    let mut effort = "medium".to_owned();
    let mut enabled = true;
    match config {
        Some(ReasoningConfig::Disabled) => enabled = false,
        Some(ReasoningConfig::Effort(level)) => effort.clone_from(level),
        None => {}
    }
    let supported: &[&str] = if is_xai {
        if is_grok_46_family(model) {
            &XAI_GROK46
        } else {
            &XAI_LEGACY
        }
    } else {
        route_efforts(model, base_url)
    };
    if supported.is_empty() {
        return (None, false);
    }
    if !enabled {
        let has_none = supported.contains(&"none");
        return (has_none.then(|| "none".to_owned()), false);
    }
    (Some(clamp(&effort, supported)), true)
}

fn resolve_with_provider(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    is_xai: bool,
    provider: Option<&str>,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
) -> (Option<String>, bool) {
    if is_xai {
        return resolve_with(model, base_url, config, true);
    }
    let codex_backend = route::is_codex_backend(base_url);
    let official_openai = codex_backend || route::is_openai_api_origin(base_url);
    if !official_openai
        && let Some(resolved) = resolve_with_declared(
            model,
            base_url,
            config,
            request_policy::declared_efforts(provider, base_url, model, router_efforts),
        )
    {
        return resolved;
    }
    resolve_with(model, base_url, config, false)
}

/// Summary-call reasoning controls (`_CodexCompletionsAdapter._build_responses_kwargs`): task
/// `extra_body.reasoning` wins over the model reasoning config; falsy effort falls back to
/// `medium`, disabled becomes `effort: "none"` where supported, and chat-era OpenAI models get
/// no reasoning field at all.
pub(super) fn summary_fields_for_provider(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    extra_reasoning: Option<&Value>,
    is_xai: bool,
    provider: Option<&str>,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
) -> (Option<Value>, Vec<&'static str>) {
    if extra_reasoning.is_none() && config.is_none() {
        return (None, Vec::new());
    }
    let derived;
    let config = match extra_reasoning {
        Some(Value::Object(map)) => {
            let enabled = map.get("enabled").and_then(Value::as_bool) != Some(false);
            if !enabled {
                derived = Some(ReasoningConfig::Disabled);
            } else {
                let effort = map
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|effort| !effort.is_empty())
                    .unwrap_or("medium");
                if effort.eq_ignore_ascii_case("none") {
                    derived = Some(ReasoningConfig::Disabled);
                } else {
                    derived = Some(ReasoningConfig::Effort(effort.to_owned()));
                }
            }
            derived.as_ref()
        }
        _ => config,
    };
    fields_for_provider(
        model,
        base_url,
        config,
        is_xai,
        provider,
        router_efforts,
        false,
        None,
        false,
    )
}

/// Provider/host-aware `enabled` (profile-declared vocabularies applied).
pub(super) fn enabled_with_provider(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    is_xai: bool,
    provider: Option<&str>,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
) -> bool {
    resolve_with_provider(model, base_url, config, is_xai, provider, router_efforts).1
}

/// The `reasoning` / `include` request fields (`_reasoning_fields`). Returns
/// `(reasoning, include)`.
#[cfg(test)]
pub(super) fn fields_for(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    is_xai: bool,
    profile_reasoning: bool,
    profile_payload: Option<&Value>,
    all_turns: bool,
) -> (Option<Value>, Vec<&'static str>) {
    fields_with_resolved(
        model,
        resolve_with(model, base_url, config, is_xai),
        is_xai,
        profile_reasoning,
        profile_payload,
        all_turns,
    )
}

/// Provider-aware fields: profile-declared vocabularies (host first, then provider name) apply
/// before the built-in Codex per-model ladder, mirroring upstream `_profile_declared_efforts`.
#[allow(clippy::too_many_arguments)]
pub(super) fn fields_for_provider(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
    is_xai: bool,
    provider: Option<&str>,
    router_efforts: Option<&BTreeMap<String, Vec<String>>>,
    profile_reasoning: bool,
    profile_payload: Option<&Value>,
    all_turns: bool,
) -> (Option<Value>, Vec<&'static str>) {
    fields_with_resolved(
        model,
        resolve_with_provider(model, base_url, config, is_xai, provider, router_efforts),
        is_xai,
        profile_reasoning,
        profile_payload,
        all_turns,
    )
}

fn fields_with_resolved(
    model: &str,
    (effort, enabled): (Option<String>, bool),
    is_xai: bool,
    profile_reasoning: bool,
    profile_payload: Option<&Value>,
    all_turns: bool,
) -> (Option<Value>, Vec<&'static str>) {
    const INCLUDE: &str = "reasoning.encrypted_content";
    if enabled && is_xai {
        if grok_supports_reasoning_effort(model) {
            return (
                Some(json!({"effort": effort.unwrap_or_default()})),
                vec![INCLUDE],
            );
        }
        return (None, vec![INCLUDE]);
    }
    if enabled {
        if profile_reasoning {
            let payload = profile_payload.map(|payload| {
                let mut merged = payload.as_object().cloned().unwrap_or_default();
                merged.insert("summary".to_owned(), json!("auto"));
                Value::Object(merged)
            });
            return (payload, Vec::new());
        }
        let effort = effort.unwrap_or_default();
        let reasoning = if all_turns {
            json!({"effort": effort, "summary": "auto", "context": "all_turns"})
        } else {
            json!({"effort": effort, "summary": "auto"})
        };
        (Some(reasoning), vec![INCLUDE])
    } else if !profile_reasoning && !is_xai {
        let reasoning = (effort.as_deref() == Some("none")).then(|| json!({"effort": "none"}));
        (reasoning, Vec::new())
    } else {
        (None, Vec::new())
    }
}

/// Generic route wrapper retained for direct callers/tests.
#[cfg(test)]
pub(super) fn fields(
    model: &str,
    base_url: &str,
    config: Option<&ReasoningConfig>,
) -> (Option<Value>, Vec<&'static str>) {
    fields_for(model, base_url, config, false, false, None, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn effort(model: &str, url: &str, config: Option<ReasoningConfig>) -> Option<String> {
        fields(model, url, config.as_ref())
            .0
            .and_then(|v| v["effort"].as_str().map(str::to_owned))
    }

    #[test]
    fn provider_declared_efforts_apply_to_responses_before_the_codex_ladder() {
        let router = BTreeMap::from([
            (
                "grok-4.6".to_owned(),
                vec!["minimal".to_owned(), "low".to_owned(), "high".to_owned()],
            ),
            ("gpt-4.1-mini".to_owned(), Vec::new()),
        ]);
        let config = Some(ReasoningConfig::Effort("max".into()));
        let (reasoning, include) = fields_for_provider(
            "grok-4.6",
            "https://api.router.com/v1",
            config.as_ref(),
            false,
            Some("router"),
            Some(&router),
            false,
            None,
            false,
        );
        assert_eq!(
            reasoning,
            Some(json!({"effort": "high", "summary": "auto"}))
        );
        assert_eq!(include, vec!["reasoning.encrypted_content"]);

        let (reasoning, include) = fields_for_provider(
            "gpt-4.1-mini",
            "https://api.router.com/v1",
            config.as_ref(),
            false,
            Some("router"),
            Some(&router),
            false,
            None,
            false,
        );
        assert_eq!(reasoning, None);
        assert!(include.is_empty());

        // A custom relay keeps ``max``; a custom entry at the official OpenAI origin does not.
        let (reasoning, _) = fields_for_provider(
            "deepseek-flash",
            "https://relay.example/v1",
            config.as_ref(),
            false,
            Some("custom:relay"),
            None,
            false,
            None,
            false,
        );
        assert_eq!(reasoning, Some(json!({"effort": "max", "summary": "auto"})));
        let (reasoning, _) = fields_for_provider(
            "gpt-5.2",
            "https://api.openai.com/v1",
            config.as_ref(),
            false,
            Some("custom:oai"),
            None,
            false,
            None,
            false,
        );
        assert_eq!(
            reasoning,
            Some(json!({"effort": "xhigh", "summary": "auto"}))
        );
    }

    #[test]
    fn clamps_to_nearest_weaker_level_and_handles_disable() {
        let loopback = "http://127.0.0.1:1/v1";
        let level = |l: &str| Some(ReasoningConfig::Effort(l.into()));
        assert_eq!(effort("m", loopback, None).as_deref(), Some("medium"));
        assert_eq!(
            effort("m", loopback, level("ultra")).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            effort("m", loopback, level("minimal")).as_deref(),
            Some("low")
        );
        assert_eq!(
            effort("gpt-5.6", loopback, level("max")).as_deref(),
            Some("max")
        );
        assert_eq!(
            effort("m", loopback, level("Fast")).as_deref(),
            Some("Fast")
        );
        assert_eq!(
            effort("m", loopback, Some(ReasoningConfig::Disabled)).as_deref(),
            Some("none")
        );
        // Astra has no wire disable level and is legacy off the official host.
        assert_eq!(
            fields(
                "gpt-6-astra",
                "https://api.openai.com/v1",
                Some(&ReasoningConfig::Disabled)
            )
            .0,
            None
        );
        assert_eq!(effort("gpt-4o", "https://api.openai.com/v1", None), None);
        assert!(
            fields("gpt-4o", "https://api.openai.com/v1", None)
                .1
                .is_empty()
        );
        assert_eq!(effort("gpt-4o", loopback, None).as_deref(), Some("medium"));
    }
}
