//! Reasoning display settings (`display.show_reasoning`,
//! `display.reasoning_full` and per-platform `display.platforms.<name>.show_reasoning`).
//!
//! Mirrors upstream's display configuration at the pinned commit. Parsing is
//! tolerant: a malformed value keeps the upstream default (reasoning shown,
//! clamped) instead of failing the whole profile config.

use std::collections::BTreeMap;

use saphyr::{Scalar, Yaml};

use crate::yaml::{field, scalar};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReasoningDisplayConfig {
    /// `display.show_reasoning` (default `true`).
    pub show_reasoning: bool,
    /// `display.reasoning_full` (default `false`): show all reasoning lines
    /// instead of the clamped preview.
    pub reasoning_full: bool,
    /// `display.show_commentary` (default `true`): Codex Responses commentary is
    /// delivered as interim assistant text when true, else stays on the reasoning channel.
    pub show_commentary: bool,
    platform_show_reasoning: BTreeMap<String, bool>,
}

impl Default for ReasoningDisplayConfig {
    fn default() -> Self {
        Self {
            show_reasoning: true,
            reasoning_full: false,
            show_commentary: true,
            platform_show_reasoning: BTreeMap::new(),
        }
    }
}

impl ReasoningDisplayConfig {
    /// Whether reasoning is shown for `platform`, applying a per-platform
    /// override (`display.platforms.<platform>.show_reasoning`) when set.
    pub fn show_for_platform(&self, platform: Option<&str>) -> bool {
        platform
            .map(|name| name.trim().to_ascii_lowercase())
            .and_then(|name| self.platform_show_reasoning.get(&name).copied())
            .unwrap_or(self.show_reasoning)
    }
}

fn truthy(node: &Yaml<'_>) -> Option<bool> {
    match scalar(node)? {
        Scalar::Boolean(value) => Some(value),
        Scalar::Integer(value) => Some(value != 0),
        Scalar::String(value) => {
            let value = value.trim().to_ascii_lowercase();
            Some(!matches!(
                value.as_str(),
                "0" | "false" | "no" | "off" | "none" | ""
            ))
        }
        _ => None,
    }
}

fn key_text(node: &Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(value) => Some(value.trim().to_ascii_lowercase()),
        _ => None,
    }
}

/// Parse the profile root's display reasoning settings.
pub(crate) fn parse(root: &Yaml<'_>) -> ReasoningDisplayConfig {
    let mut config = ReasoningDisplayConfig::default();
    let Some(display) = field(root, "display") else {
        return config;
    };
    if let Some(value) = field(display, "show_reasoning").and_then(truthy) {
        config.show_reasoning = value;
    }
    if let Some(value) = field(display, "reasoning_full").and_then(truthy) {
        config.reasoning_full = value;
    }
    if let Some(value) = field(display, "show_commentary").and_then(truthy) {
        config.show_commentary = value;
    }
    if let Some(platforms) = field(display, "platforms").and_then(Yaml::as_mapping) {
        for (key, value) in platforms {
            let Some(platform) = key_text(key) else {
                continue;
            };
            if let Some(show) = field(value, "show_reasoning").and_then(truthy) {
                config.platform_show_reasoning.insert(platform, show);
            }
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::document_for;

    fn parse_doc(document: &str) -> ReasoningDisplayConfig {
        document_for(document)
            .unwrap()
            .as_ref()
            .map(parse)
            .unwrap_or_default()
    }

    #[test]
    fn defaults_show_reasoning_and_allow_platform_overrides() {
        let default = ReasoningDisplayConfig::default();
        assert!(default.show_reasoning);
        assert!(!default.reasoning_full);
        assert!(default.show_commentary);
        assert!(default.show_for_platform(Some("cli")));

        let parsed = parse_doc(
            "display:\n  show_reasoning: false\n  reasoning_full: true\n  show_commentary: false\n  platforms:\n    cli:\n      show_reasoning: true\n    telegram:\n      show_reasoning: \"off\"\n",
        );
        assert!(!parsed.show_reasoning);
        assert!(parsed.reasoning_full);
        assert!(!parsed.show_commentary);
        assert!(parsed.show_for_platform(Some("cli")));
        assert!(!parsed.show_for_platform(Some("telegram")));
        assert!(!parsed.show_for_platform(Some("api_server")));
    }

    #[test]
    fn malformed_values_keep_defaults() {
        let parsed = parse_doc("display:\n  show_reasoning: nope\n  reasoning_full: [1]\n");
        assert_eq!(parsed, ReasoningDisplayConfig::default());
    }
}
