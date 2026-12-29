//! Child model route resolution for `delegate_task`.
//!
//! A delegated child inherits the parent's exact route unless the `delegation` config
//! pins `provider`, `base_url` or `api_key` (the upstream `_resolve_delegation_credentials`
//! branches). `delegation.model` alone overrides only the model name. The resolver returns
//! the built model plus the effective route metadata used for the result entry and for
//! nested orchestrator children.

use std::path::Path;

use hermes_config::delegation::DelegationRoute as DelegationRouteConfig;
use hermes_config::model::{ModelConfig, ReasoningConfig};
use serde_json::Value;

use crate::api_mode::ApiMode;
use crate::auxiliary;
use crate::model::ChatModel;

/// The parent's live route, inherited by children when the delegation route is not pinned.
#[derive(Clone, Debug)]
pub struct ParentRoute {
    pub provider: Option<String>,
    pub model: String,
    pub base_url: String,
    pub mode: ApiMode,
    pub api_key: Option<String>,
}

/// The route a child actually ran on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedChildRoute {
    pub model: String,
    pub provider: Option<String>,
    pub base_url: String,
    pub mode: ApiMode,
}

const VALID_EFFORTS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

fn reasoning_for(
    config: &ModelConfig,
    route: &DelegationRouteConfig,
    model: &str,
) -> Option<ReasoningConfig> {
    if let Some(raw) = route.reasoning_effort.as_deref() {
        let value = raw.trim().to_ascii_lowercase();
        match value.as_str() {
            "none" | "false" | "disabled" => return Some(ReasoningConfig::Disabled),
            level if VALID_EFFORTS.contains(&level) => {
                return Some(ReasoningConfig::Effort(value));
            }
            // An unknown level warns and inherits the parent level upstream.
            _ => {}
        }
    }
    config.reasoning_for_model(model)
}

fn route_mode(
    route: &DelegationRouteConfig,
    parent: &ParentRoute,
    provider: Option<&str>,
    base_url: &str,
) -> ApiMode {
    if let Some(mode) = route
        .api_mode
        .as_deref()
        .and_then(|mode| ApiMode::configured(Some(mode)).ok())
    {
        return mode;
    }
    if let Some(provider) = provider {
        let normalized = hermes_config::providers::normalize_name(provider);
        if let Some(profile) = crate::registry::profile(&normalized)
            .or_else(|| crate::registry::route_profile(&normalized))
            && let Some(mode) = crate::registry::declared_api_mode(profile)
        {
            return mode;
        }
    }
    if !base_url.is_empty() {
        return ApiMode::infer_from_url(base_url);
    }
    parent.mode
}

/// Build the child model on its inherited or overridden route.
#[allow(clippy::too_many_arguments)]
pub fn resolve_child_model(
    parent: &ParentRoute,
    route: &DelegationRouteConfig,
    config: &ModelConfig,
    profile_root: &Path,
    session_id: Option<&str>,
    definitions: Vec<Value>,
    system_prompt: Option<String>,
) -> Result<(ChatModel, ResolvedChildRoute), String> {
    let effective_model = route
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_else(|| parent.model.clone());
    let provider = route
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|provider| !provider.is_empty() && !provider.eq_ignore_ascii_case("auto"));
    let base_url = route
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(|url| url.trim_end_matches('/').to_owned());

    if provider.is_some() || base_url.is_some() {
        let direct = provider.is_none()
            || matches!(
                provider.map(str::to_ascii_lowercase).as_deref(),
                Some("custom")
            );
        let api_key = route
            .api_key
            .clone()
            .filter(|key| !key.trim().is_empty())
            .or_else(|| direct.then(|| parent.api_key.clone()).flatten());
        let auxiliary_route = hermes_config::model::AuxiliaryRoute {
            provider: provider.map(str::to_owned),
            model: Some(effective_model.clone()),
            base_url: base_url.clone(),
            api_key,
            key_env: None,
            api_mode: route.api_mode.clone(),
            ..Default::default()
        };
        let (chat, label) = auxiliary::resolve_for_native_with_headers(
            profile_root,
            session_id,
            &auxiliary_route,
            &effective_model,
            &config.custom_providers,
            definitions,
            system_prompt,
            &config.native,
            &config.default_headers,
        )
        .ok_or_else(|| match provider {
            Some(provider) => format!(
                "Cannot resolve delegation provider '{provider}': check that the provider is configured (API key set, valid provider name), or set delegation.base_url/delegation.api_key for a direct endpoint."
            ),
            None => format!(
                "Cannot resolve delegation.base_url '{}'. Check the URL and delegation.api_mode/api_key.",
                base_url.as_deref().unwrap_or("")
            ),
        })?;
        let resolved_base = base_url
            .clone()
            .or_else(|| {
                let normalized = hermes_config::providers::normalize_name(&label);
                crate::registry::profile(&normalized)
                    .or_else(|| crate::registry::route_profile(&normalized))
                    .map(|profile| profile.base_url.to_owned())
            })
            .or_else(|| {
                crate::custom::find(&config.custom_providers, &label)
                    .map(|entry| entry.base_url.clone())
            })
            .unwrap_or_else(|| parent.base_url.clone());
        let mode = route_mode(route, parent, Some(&label), &resolved_base);
        return Ok((
            chat,
            ResolvedChildRoute {
                model: effective_model,
                provider: Some(label),
                base_url: resolved_base,
                mode,
            },
        ));
    }

    // Pure inheritance: the parent's provider/endpoint, optionally with a model override.
    let reasoning = reasoning_for(config, route, &effective_model);
    let custom = parent
        .provider
        .as_deref()
        .and_then(|name| crate::custom::find(&config.custom_providers, name))
        .map(|entry| {
            crate::custom::route(
                entry,
                Some(parent.base_url.as_str()).filter(|url| !url.is_empty()),
                parent.api_key.clone(),
                Some(parent.mode),
                None,
            )
        });
    let chat = if let Some(route) = custom {
        let transport = crate::registry::transport(route.mode);
        let chat = transport
            .plain(
                &route.base_url,
                effective_model.clone(),
                definitions,
                system_prompt,
            )
            .map_err(|error| format!("Cannot build delegated child model: {error}"))?;
        let chat = crate::custom::finish(chat, &route)
            .map_err(|error| format!("Cannot configure delegated child route: {error}"))?;
        let mut provider = parent.provider.clone();
        let mut base_url = route.base_url;
        if provider.is_none() {
            provider = Some(route.provider);
            if base_url.is_empty() {
                base_url = parent.base_url.clone();
            }
        }
        return Ok((
            chat,
            ResolvedChildRoute {
                model: effective_model,
                provider,
                base_url,
                mode: parent.mode,
            },
        ));
    } else {
        let build = crate::registry::Build {
            base_url: &parent.base_url,
            model: effective_model.clone(),
            mode: parent.mode,
            stream: false,
            definitions,
            system_prompt: system_prompt.clone(),
            static_system_prefix: None,
            session_system_prompt: system_prompt,
            provider: parent.provider.as_deref(),
            session_source: Some("subagent"),
            custom_providers: Some(&config.custom_providers),
            cache_ttl: config.cache_ttl,
            route_ttl_ceilings: &config.route_ttl_ceilings,
            reasoning,
        };
        crate::custom::build(build)
            .map_err(|error| format!("Cannot build delegated child model: {error}"))?
            .with_native_options(&config.native)
    };
    Ok((
        chat,
        ResolvedChildRoute {
            model: effective_model,
            provider: parent.provider.clone(),
            base_url: parent.base_url.clone(),
            mode: parent.mode,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_config::delegation::DelegationConfig;
    use hermes_config::model::ModelConfig;

    fn parent() -> ParentRoute {
        ParentRoute {
            provider: Some("custom".to_owned()),
            model: "parent-model".to_owned(),
            base_url: "http://127.0.0.1:9/v1".to_owned(),
            mode: ApiMode::ChatCompletions,
            api_key: Some("parent-key".to_owned()),
        }
    }

    #[test]
    fn model_only_override_inherits_parent_endpoint() {
        let config = ModelConfig::parse("").unwrap();
        let delegation = DelegationConfig::parse("delegation:\n  model: child-model\n").unwrap();
        let (model, route) = resolve_child_model(
            &parent(),
            &delegation.route,
            &config,
            Path::new("."),
            None,
            Vec::new(),
            Some("child prompt".to_owned()),
        )
        .unwrap();
        assert_eq!(route.model, "child-model");
        assert_eq!(route.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(route.provider.as_deref(), Some("custom"));
        assert_eq!(model.name(), Some("child-model"));
    }

    #[test]
    fn base_url_override_uses_direct_endpoint_and_api_mode() {
        let config = ModelConfig::parse("").unwrap();
        let delegation = DelegationConfig::parse(
            "delegation:\n  base_url: http://127.0.0.1:10/v1\n  api_mode: chat_completions\n  model: remote-model\n",
        )
        .unwrap();
        let (model, route) = resolve_child_model(
            &parent(),
            &delegation.route,
            &config,
            Path::new("."),
            None,
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(route.model, "remote-model");
        assert_eq!(route.base_url, "http://127.0.0.1:10/v1");
        assert_eq!(route.provider.as_deref(), Some("custom"));
        assert_eq!(route.mode, ApiMode::ChatCompletions);
        assert_eq!(model.name(), Some("remote-model"));
    }

    #[test]
    fn named_custom_provider_override_resolves_its_endpoint_and_key() {
        let config = ModelConfig::parse(
            "providers:\n  proxy:\n    api: https://proxy.test/v1\n    api_key: sk-proxy-secret\n",
        )
        .unwrap();
        let delegation =
            DelegationConfig::parse("delegation:\n  provider: proxy\n  model: proxy-model\n")
                .unwrap();
        let (_model, route) = resolve_child_model(
            &parent(),
            &delegation.route,
            &config,
            Path::new("."),
            None,
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(route.provider.as_deref(), Some("proxy"));
        assert_eq!(route.model, "proxy-model");
        assert_eq!(route.base_url, "https://proxy.test/v1");
    }
}
