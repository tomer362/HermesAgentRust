//! Cron `pinned=True` main-agent model capture (`cron/jobs_model_pin.py::_main_model_pin`).
//!
//! Resolves the profile's current `(provider, model)` pair without mutating config. Named custom
//! provider display names are mapped back to their durable `custom:<key>` identity so a pinned job
//! can replay the same route even when `model.provider` spells the display name.

use std::path::Path;

use crate::model::ModelConfig;
use crate::profile_config;
use crate::providers::{CustomProvider, normalize_name};

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn custom_identity(entry: &CustomProvider) -> String {
    let raw = entry
        .provider_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
        .unwrap_or(&entry.name);
    let normalized = normalize_name(raw);
    if normalized.starts_with("custom:") {
        normalized
    } else {
        format!("custom:{normalized}")
    }
}

fn entry_for_provider<'a>(config: &'a ModelConfig, provider: &str) -> Option<&'a CustomProvider> {
    if let Some(entry) = config.custom_providers.find(provider, false) {
        return Some(entry);
    }
    if let Some(entry) = config.custom_providers.find(provider, true) {
        return Some(entry);
    }
    // A bare `custom` provider names the entry owning `model.base_url`, matching upstream
    // `canonical_custom_identity(base_url=...)`.
    if provider.eq_ignore_ascii_case("custom")
        && let Some(base_url) = config.base_url.as_deref()
    {
        return config.custom_providers.find_by_base_url(base_url);
    }
    None
}

fn entry_for_model<'a>(config: &'a ModelConfig, model: &str) -> Option<&'a CustomProvider> {
    config.custom_providers.entries.iter().find(|entry| {
        entry
            .model
            .as_deref()
            .is_some_and(|candidate| candidate.trim().eq_ignore_ascii_case(model.trim()))
            || entry
                .models
                .keys()
                .any(|candidate| candidate.trim().eq_ignore_ascii_case(model.trim()))
    })
}

/// Resolve the current main-agent `(provider, model)` pin for `root`.
///
/// `(None, None)` when no model is configured; the job then stays unpinned. Provider names are
/// normalized to lowercase and custom endpoints recover their durable `custom:<name>` identity.
pub fn main_model_pin(root: &Path) -> Result<(Option<String>, Option<String>), String> {
    let source = profile_config::read_config(root)
        .map_err(|error| format!("read profile config: {error}"))?;
    let config = ModelConfig::parse_for_profile(root, &source)
        .map_err(|error| format!("read profile model settings: {error}"))?;
    let Some(model) = clean(config.model.as_deref()) else {
        return Ok((None, None));
    };
    let mut provider = clean(config.provider.as_deref()).map(|value| value.to_ascii_lowercase());
    let raw_provider = clean(config.provider.as_deref());
    if let Some(raw) = raw_provider.as_deref() {
        if raw.eq_ignore_ascii_case("custom") {
            if let Some(entry) =
                entry_for_provider(&config, raw).or_else(|| entry_for_model(&config, &model))
            {
                provider = Some(custom_identity(entry));
            }
        } else if let Some(entry) = entry_for_provider(&config, raw) {
            provider = Some(custom_identity(entry));
        }
    }
    Ok((provider, Some(model)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.yaml"), config).unwrap();
        dir
    }

    #[test]
    fn captures_plain_provider_model_and_no_model_stays_unpinned() {
        let dir = profile("model:\n  default: main-model\n  provider: OpenRouter\n");
        assert_eq!(
            main_model_pin(dir.path()).unwrap(),
            (Some("openrouter".to_owned()), Some("main-model".to_owned()))
        );
        let empty = profile("model:\n  provider: openrouter\n");
        assert_eq!(main_model_pin(empty.path()).unwrap(), (None, None));
    }

    #[test]
    fn custom_display_name_heals_to_config_key_identity_and_bare_custom_matches_endpoint() {
        let dir = profile(
            "model:\n  default: cool-model-1\n  provider: My Endpoint Display\nproviders:\n  my-endpoint:\n    name: My Endpoint Display\n    api: https://example.invalid/v1\n    default_model: cool-model-1\n",
        );
        assert_eq!(
            main_model_pin(dir.path()).unwrap(),
            (
                Some("custom:my-endpoint".to_owned()),
                Some("cool-model-1".to_owned())
            )
        );

        let bare = profile(
            "model:\n  default: local-model\n  provider: custom\n  base_url: http://127.0.0.1:8080/v1/\nproviders:\n  local-box:\n    base_url: http://127.0.0.1:8080/v1\n    model: local-model\n",
        );
        assert_eq!(
            main_model_pin(bare.path()).unwrap(),
            (
                Some("custom:local-box".to_owned()),
                Some("local-model".to_owned())
            )
        );

        let legacy = profile(
            "model:\n  default: legacy-model\n  provider: Legacy Endpoint\ncustom_providers:\n  - name: Legacy Endpoint\n    base_url: https://legacy.invalid/v1\n    model: legacy-model\n",
        );
        assert_eq!(
            main_model_pin(legacy.path()).unwrap(),
            (
                Some("custom:legacy-endpoint".to_owned()),
                Some("legacy-model".to_owned())
            )
        );
    }
}
