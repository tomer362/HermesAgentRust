//! Settings of the post-turn background review (`agent/background_review.py`,
//! `agent/agent_init.py`): `auxiliary.background_review`, `memory.nudge_interval` and
//! `skills.creation_nudge_interval`.

use std::io;

use saphyr::Scalar;

use crate::model::{AuxiliaryRoute, parse_task_route};
use crate::yaml::{document_for, field, scalar};

const DEFAULT_NUDGE_INTERVAL: u64 = 10;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReviewConfig {
    /// `auxiliary.background_review.enabled` (upstream default on, fail-open).
    pub enabled: bool,
    /// `auxiliary.background_review` when it routes to its own provider and model; unset (or a
    /// route lacking either) runs the review on the main model.
    pub route: Option<AuxiliaryRoute>,
    /// `memory.nudge_interval`: user turns between memory reviews; `0` disables them.
    pub memory_nudge_interval: u64,
    /// `skills.creation_nudge_interval`: tool-calling iterations between skill reviews; `0`
    /// disables them.
    pub skill_nudge_interval: u64,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            route: None,
            memory_nudge_interval: DEFAULT_NUDGE_INTERVAL,
            skill_nudge_interval: DEFAULT_NUDGE_INTERVAL,
        }
    }
}

/// `int(value)` for a YAML scalar, `None` when Python's `int()` would refuse it.
fn integer(node: &saphyr::Yaml<'_>) -> Option<i64> {
    match scalar(node)? {
        Scalar::Integer(value) => Some(value),
        Scalar::Boolean(value) => Some(i64::from(value)),
        Scalar::FloatingPoint(value) => {
            let value = value.into_inner();
            value.is_finite().then_some(value.trunc() as i64)
        }
        Scalar::String(text) => text.trim().parse().ok(),
        Scalar::Null => None,
    }
}

impl ReviewConfig {
    /// Parse and resolve secret references in the `background_review` route.
    pub fn parse_for_profile(root: &std::path::Path, document: &str) -> io::Result<Self> {
        let mut config = Self::parse(document)?;
        if let Some(route) = config.route.as_mut() {
            let resolver = crate::secret_refs::SecretResolver::for_profile(root);
            let fail = |error: crate::secret_refs::SecretError| io::Error::other(error);
            resolver
                .resolve_optional(&mut route.provider)
                .map_err(fail)?;
            resolver.resolve_optional(&mut route.model).map_err(fail)?;
            resolver
                .resolve_optional(&mut route.base_url)
                .map_err(fail)?;
            resolver
                .resolve_optional(&mut route.api_key)
                .map_err(fail)?;
            resolver
                .resolve_optional(&mut route.key_env)
                .map_err(fail)?;
        }
        Ok(config)
    }

    /// A missing or malformed section keeps every default, as upstream's fail-open reads do.
    pub fn parse(document: &str) -> io::Result<Self> {
        let mut config = Self::default();
        let Some(root) = document_for(document)? else {
            return Ok(config);
        };
        let interval = |section: &str, key: &str| {
            field(&root, section)
                .and_then(|section| field(section, key))
                .and_then(integer)
                .map(|value| u64::try_from(value).unwrap_or(0))
        };
        config.memory_nudge_interval =
            interval("memory", "nudge_interval").unwrap_or(DEFAULT_NUDGE_INTERVAL);
        config.skill_nudge_interval =
            interval("skills", "creation_nudge_interval").unwrap_or(DEFAULT_NUDGE_INTERVAL);
        if let Some(task) =
            field(&root, "auxiliary").and_then(|aux| field(aux, "background_review"))
            && task.is_mapping()
        {
            config.enabled = field(task, "enabled").is_none_or(|node| match scalar(node) {
                Some(Scalar::Boolean(value)) => value,
                Some(Scalar::Integer(value)) => value != 0,
                Some(Scalar::String(text)) => !matches!(
                    text.trim().to_lowercase().as_str(),
                    "0" | "false" | "no" | "off" | ""
                ),
                _ => true,
            });
            // Upstream routes only when a concrete provider and model are both named.
            config.route = parse_task_route(&root, "background_review")
                .filter(|route| route.provider.is_some() && route.model.is_some());
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_follow_upstream() {
        let config = ReviewConfig::parse("").unwrap();
        assert!(config.enabled);
        assert_eq!(config.route, None);
        assert_eq!(
            (config.memory_nudge_interval, config.skill_nudge_interval),
            (10, 10)
        );
    }

    #[test]
    fn reads_intervals_toggle_and_route() {
        let config = ReviewConfig::parse(
            "memory:\n  nudge_interval: 3\nskills:\n  creation_nudge_interval: '0'\nauxiliary:\n  background_review:\n    enabled: false\n    provider: Custom\n    model: m\n    base_url: http://x/v1\n",
        )
        .unwrap();
        assert!(!config.enabled);
        assert_eq!(config.memory_nudge_interval, 3);
        assert_eq!(config.skill_nudge_interval, 0);
        let route = config.route.unwrap();
        assert_eq!(route.provider.as_deref(), Some("custom"));
        assert_eq!(route.model.as_deref(), Some("m"));
    }

    #[test]
    fn a_route_without_provider_and_model_stays_on_the_main_model() {
        let config = ReviewConfig::parse(
            "auxiliary:\n  background_review:\n    provider: auto\n    model: m\n",
        )
        .unwrap();
        assert_eq!(config.route, None);
        assert!(config.enabled);
    }
}
