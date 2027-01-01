//! `delegation.*` configuration: limits for the bounded subagent runtime and the
//! provider/model route pinned for delegated children.
//!
//! Mirrors the readers in upstream `agent/subagents/config.py` at
//! `403e21026342e4fb5856fee10926213e10b9e678`.

use std::io;

use saphyr::{Scalar, Yaml};

use crate::yaml::{document_for, field, scalar};

pub const DEFAULT_MAX_CONCURRENT_CHILDREN: usize = 10;
pub const DEFAULT_MAX_SPAWN_DEPTH: u32 = 1;
pub const DEFAULT_MAX_ITERATIONS: usize = 250;
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 24_000;
pub const DEFAULT_ONESHOT_MAX_CHILDREN: usize = 2;

/// The explicit route a delegated child runs on. Empty fields inherit the parent's
/// route (`delegation.model` alone overrides just the model).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DelegationRoute {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_mode: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Parsed `delegation` section of `config.yaml`.
#[derive(Clone, Debug)]
pub struct DelegationConfig {
    pub backend: String,
    pub route: DelegationRoute,
    pub max_iterations: usize,
    pub max_concurrent_children: usize,
    pub max_spawn_depth: u32,
    pub orchestrator_enabled: bool,
    pub inherit_mcp_toolsets: bool,
    pub max_summary_chars: usize,
    /// `delegation.child_timeout_seconds`: `None` when unset or non-positive; a
    /// positive value has upstream's 30 second floor.
    pub child_timeout_seconds: Option<f64>,
    pub independent_completions: bool,
    pub gateway_mode: String,
    pub oneshot_max_children: usize,
    pub subagent_auto_approve: bool,
    pub compression_threshold_tokens: u64,
    /// `delegation.auto_resume`: opt-in automatic resume of persisted resumable children.
    pub auto_resume: bool,
    /// `delegation.auto_resume_deadline_minutes` (default 360).
    pub auto_resume_deadline_minutes: f64,
    /// `delegation.worktree_isolation`: opt-in per-child git worktree isolation.
    pub worktree_isolation: bool,
}

impl Default for DelegationConfig {
    fn default() -> Self {
        Self {
            backend: "default".to_owned(),
            route: DelegationRoute::default(),
            max_iterations: DEFAULT_MAX_ITERATIONS,
            max_concurrent_children: DEFAULT_MAX_CONCURRENT_CHILDREN,
            max_spawn_depth: DEFAULT_MAX_SPAWN_DEPTH,
            orchestrator_enabled: true,
            inherit_mcp_toolsets: true,
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            child_timeout_seconds: None,
            independent_completions: false,
            gateway_mode: "auto".to_owned(),
            oneshot_max_children: DEFAULT_ONESHOT_MAX_CHILDREN,
            subagent_auto_approve: false,
            compression_threshold_tokens: 0,
            auto_resume: false,
            auto_resume_deadline_minutes: 360.0,
            worktree_isolation: false,
        }
    }
}

fn text(node: &Yaml<'_>) -> Option<String> {
    match scalar(node)? {
        Scalar::String(value) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        }
        Scalar::Integer(value) => Some(value.to_string()),
        Scalar::Boolean(value) => Some(value.to_string()),
        _ => None,
    }
}

fn bool_setting(node: &Yaml<'_>) -> Option<bool> {
    match scalar(node)? {
        Scalar::Boolean(value) => Some(value),
        Scalar::Integer(value) => Some(value != 0),
        Scalar::FloatingPoint(value) => Some(value.into_inner() != 0.0),
        Scalar::String(value) => match value.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn integer_setting(node: &Yaml<'_>) -> Option<i128> {
    match scalar(node)? {
        Scalar::Integer(value) => Some(i128::from(value)),
        Scalar::FloatingPoint(value) => {
            let value = value.into_inner();
            value.is_finite().then(|| value.trunc() as i128)
        }
        Scalar::String(value) => value.trim().parse::<i128>().ok(),
        _ => None,
    }
}

fn float_setting(node: &Yaml<'_>) -> Option<f64> {
    match scalar(node)? {
        Scalar::Integer(value) => Some(value as f64),
        Scalar::FloatingPoint(value) => Some(value.into_inner()),
        Scalar::String(value) => value.trim().parse::<f64>().ok(),
        _ => None,
    }
}

impl DelegationConfig {
    /// Parse `delegation` and resolve secret references in the route fields, failing closed.
    pub fn parse_for_profile(root: &std::path::Path, document: &str) -> io::Result<Self> {
        let mut config = Self::parse(document)?;
        let resolver = crate::secret_refs::SecretResolver::for_profile(root);
        let mut fail = |error: crate::secret_refs::SecretError| io::Error::other(error);
        for slot in [
            &mut config.route.provider,
            &mut config.route.base_url,
            &mut config.route.api_key,
        ] {
            resolver.resolve_optional(slot).map_err(&mut fail)?;
        }
        Ok(config)
    }

    /// Parse the `delegation` section. Missing values and malformed scalars fall back
    /// to upstream's defaults instead of failing the whole profile.
    pub fn parse(document: &str) -> io::Result<Self> {
        let mut config = Self::default();
        let root = document_for(document)?;
        let Some(section) = root.as_ref().and_then(|root| field(root, "delegation")) else {
            return Ok(config);
        };
        if !section.is_mapping() {
            return Ok(config);
        }
        let setting = |key: &str| field(section, key).and_then(text);
        if let Some(backend) = setting("backend") {
            config.backend = backend.to_lowercase();
        }
        config.route = DelegationRoute {
            model: setting("model"),
            provider: setting("provider")
                .map(|provider| provider.to_lowercase())
                .filter(|provider| provider != "auto"),
            base_url: setting("base_url").map(|url| url.trim_end_matches('/').to_owned()),
            api_key: setting("api_key"),
            api_mode: setting("api_mode").map(|mode| mode.to_lowercase()),
            reasoning_effort: setting("reasoning_effort"),
        };
        if let Some(value) = field(section, "max_iterations").and_then(integer_setting) {
            config.max_iterations = usize::try_from(value.max(1)).unwrap_or(usize::MAX);
        }
        if let Some(value) = field(section, "max_concurrent_children").and_then(integer_setting) {
            config.max_concurrent_children = usize::try_from(value.max(1)).unwrap_or(usize::MAX);
        }
        if let Some(value) = field(section, "max_spawn_depth").and_then(integer_setting) {
            config.max_spawn_depth = u32::try_from(value.max(1)).unwrap_or(u32::MAX);
        }
        if let Some(value) = field(section, "orchestrator_enabled").and_then(bool_setting) {
            config.orchestrator_enabled = value;
        }
        if let Some(value) = field(section, "inherit_mcp_toolsets").and_then(bool_setting) {
            config.inherit_mcp_toolsets = value;
        }
        if let Some(value) = field(section, "max_summary_chars").and_then(integer_setting) {
            config.max_summary_chars = usize::try_from(value.max(0)).unwrap_or(0);
        }
        if let Some(value) = field(section, "child_timeout_seconds").and_then(float_setting) {
            config.child_timeout_seconds = if value <= 0.0 {
                None
            } else {
                Some(value.max(30.0))
            };
        }
        if let Some(value) = field(section, "independent_completions").and_then(bool_setting) {
            config.independent_completions = value;
        }
        if let Some(value) = setting("gateway_mode") {
            config.gateway_mode = value.to_lowercase();
        }
        if let Some(value) = field(section, "oneshot_max_children").and_then(integer_setting) {
            config.oneshot_max_children = usize::try_from(value.max(0)).unwrap_or(0);
        }
        if let Some(value) = field(section, "subagent_auto_approve").and_then(bool_setting) {
            config.subagent_auto_approve = value;
        }
        if let Some(value) =
            field(section, "compression_threshold_tokens").and_then(integer_setting)
            && value >= 16_000
        {
            config.compression_threshold_tokens = u64::try_from(value).unwrap_or(0);
        }
        if let Some(value) = field(section, "auto_resume").and_then(bool_setting) {
            config.auto_resume = value;
        }
        if let Some(value) = field(section, "auto_resume_deadline_minutes").and_then(float_setting)
            && value >= 0.0
        {
            config.auto_resume_deadline_minutes = value;
        }
        if let Some(value) = field(section, "worktree_isolation").and_then(bool_setting) {
            config.worktree_isolation = value;
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_without_a_section_or_with_a_malformed_one() {
        let defaults = DelegationConfig::parse("").unwrap();
        assert_eq!(defaults.max_iterations, 250);
        assert_eq!(defaults.max_concurrent_children, 10);
        assert_eq!(defaults.max_spawn_depth, 1);
        assert!(defaults.orchestrator_enabled);
        let malformed = DelegationConfig::parse("delegation: nope\n").unwrap();
        assert_eq!(malformed.max_iterations, 250);
    }

    #[test]
    fn limits_and_route_are_read() {
        let config = DelegationConfig::parse(
            "delegation:\n  model: child-model\n  provider: OpenRouter\n  base_url: https://example.test/v1/\n  api_key: k\n  api_mode: Codex_Responses\n  max_iterations: 12\n  max_concurrent_children: 3\n  max_spawn_depth: 0\n  orchestrator_enabled: false\n  max_summary_chars: 0\n  child_timeout_seconds: 5\n  independent_completions: 'on'\n  gateway_mode: Inline\n  oneshot_max_children: 4\n  compression_threshold_tokens: 20000\n",
        )
        .unwrap();
        assert_eq!(config.route.model.as_deref(), Some("child-model"));
        assert_eq!(config.route.provider.as_deref(), Some("openrouter"));
        assert_eq!(
            config.route.base_url.as_deref(),
            Some("https://example.test/v1")
        );
        assert_eq!(config.route.api_mode.as_deref(), Some("codex_responses"));
        assert_eq!(config.max_iterations, 12);
        assert_eq!(config.max_concurrent_children, 3);
        assert_eq!(config.max_spawn_depth, 1, "depth floors at one");
        assert!(!config.orchestrator_enabled);
        assert_eq!(config.max_summary_chars, 0);
        assert_eq!(config.child_timeout_seconds, Some(30.0));
        assert!(config.independent_completions);
        assert_eq!(config.gateway_mode, "inline");
        assert_eq!(config.oneshot_max_children, 4);
        assert_eq!(config.compression_threshold_tokens, 20_000);
    }

    #[test]
    fn bad_scalars_keep_defaults() {
        let config = DelegationConfig::parse(
            "delegation:\n  max_iterations: nope\n  max_concurrent_children: 0\n  child_timeout_seconds: -2\n  compression_threshold_tokens: 100\n",
        )
        .unwrap();
        assert_eq!(config.max_iterations, 250);
        assert_eq!(config.max_concurrent_children, 1);
        assert_eq!(config.child_timeout_seconds, None);
        assert_eq!(config.compression_threshold_tokens, 0);
    }
}
