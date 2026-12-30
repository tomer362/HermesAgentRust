//! Settings of the post-turn background review (`agent/background_review.py`,
//! `agent/agent_init.py`): `auxiliary.background_review`, `memory.nudge_interval` and
//! `skills.creation_nudge_interval`.

use std::collections::BTreeMap;
use std::io;

use saphyr::{Scalar, Yaml};

use crate::model::{AuxiliaryRoute, parse_task_route};
use crate::yaml::{document_for, field, scalar};

const DEFAULT_NUDGE_INTERVAL: u64 = 10;

/// `display.memory_notifications` (or a platform override): how the post-turn review summary
/// is surfaced (`off` suppresses it, `on` shows generic lines, `verbose` adds previews).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MemoryNotificationMode {
    Off,
    #[default]
    On,
    Verbose,
}

impl MemoryNotificationMode {
    fn parse(node: &Yaml<'_>) -> Option<Self> {
        match scalar(node)? {
            Scalar::Boolean(true) => Some(Self::On),
            Scalar::Boolean(false) => Some(Self::Off),
            Scalar::Integer(value) => Some(if value == 0 { Self::Off } else { Self::On }),
            Scalar::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "off" | "false" | "0" | "no" | "disabled" => Some(Self::Off),
                "verbose" => Some(Self::Verbose),
                "on" | "true" | "1" | "yes" | "enabled" => Some(Self::On),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Verbose => "verbose",
        }
    }
}

pub const DEFAULT_DEFER_MAX_AGE_S: f64 = 30.0 * 60.0;

/// `auxiliary.background_review.defer`: `auto` (queue on managed local endpoints) or `never`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReviewDeferMode {
    #[default]
    Auto,
    Never,
}

impl ReviewDeferMode {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase) {
            Some(ref value) if value == "never" => Self::Never,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Never => "never",
        }
    }
}

fn defer_max_age(node: &Yaml<'_>) -> Option<f64> {
    let value = match scalar(node)? {
        Scalar::Integer(value) => value as f64,
        Scalar::FloatingPoint(value) => value.into_inner(),
        Scalar::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (value.is_finite() && value > 0.0).then_some(value)
}

#[derive(Clone, Debug, PartialEq)]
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
    /// `auxiliary.background_review.max_input_tokens`; `None`/malformed derives the default
    /// budget from the review model's context window, `<= 0` disables the aggregate cap.
    pub max_input_tokens: Option<i64>,
    /// `auxiliary.background_review.extra_tools`: named parent tools admitted to the review
    /// dispatch whitelist (trimmed, deduplicated, stable order).
    pub extra_tools: Vec<String>,
    /// `display.memory_notifications` (default `on`).
    pub memory_notifications: MemoryNotificationMode,
    pub platform_memory_notifications: BTreeMap<String, MemoryNotificationMode>,
    /// `auxiliary.background_review.defer` (`auto` default / `never`).
    pub defer: ReviewDeferMode,
    /// `auxiliary.background_review.defer_max_age_s` (default 30 min, non-positive falls back).
    pub defer_max_age_s: f64,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            route: None,
            memory_nudge_interval: DEFAULT_NUDGE_INTERVAL,
            skill_nudge_interval: DEFAULT_NUDGE_INTERVAL,
            max_input_tokens: None,
            extra_tools: Vec::new(),
            memory_notifications: MemoryNotificationMode::On,
            platform_memory_notifications: BTreeMap::new(),
            defer: ReviewDeferMode::Auto,
            defer_max_age_s: DEFAULT_DEFER_MAX_AGE_S,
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
            config.max_input_tokens = field(task, "max_input_tokens").and_then(integer);
            let mut extra_tools: Vec<String> = Vec::new();
            if let Some(items) = field(task, "extra_tools").and_then(Yaml::as_sequence) {
                for item in items {
                    let Some(Scalar::String(name)) = scalar(item) else {
                        continue;
                    };
                    let name = name.trim();
                    if !name.is_empty() && !extra_tools.iter().any(|existing| existing == name) {
                        extra_tools.push(name.to_owned());
                    }
                }
            }
            config.extra_tools = extra_tools;
            config.defer = ReviewDeferMode::parse(
                field(task, "defer")
                    .and_then(scalar)
                    .and_then(|value| match value {
                        Scalar::String(text) => Some(text),
                        _ => None,
                    })
                    .as_deref(),
            );
            config.defer_max_age_s = field(task, "defer_max_age_s")
                .and_then(defer_max_age)
                .unwrap_or(DEFAULT_DEFER_MAX_AGE_S);
        }
        if let Some(display) = field(&root, "display") {
            if let Some(mode) =
                field(display, "memory_notifications").and_then(MemoryNotificationMode::parse)
            {
                config.memory_notifications = mode;
            }
            if let Some(platforms) = field(display, "platforms").and_then(Yaml::as_mapping) {
                for (key, value) in platforms {
                    let Some(Scalar::String(platform)) = scalar(key) else {
                        continue;
                    };
                    let platform = platform.trim().to_ascii_lowercase();
                    if platform.is_empty() {
                        continue;
                    }
                    if let Some(mode) =
                        field(value, "memory_notifications").and_then(MemoryNotificationMode::parse)
                    {
                        config.platform_memory_notifications.insert(platform, mode);
                    }
                }
            }
        }
        Ok(config)
    }

    /// Effective notification mode for a platform, honoring
    /// `display.platforms.<platform>.memory_notifications`.
    pub fn notification_mode_for(&self, platform: Option<&str>) -> MemoryNotificationMode {
        platform
            .map(|name| name.trim().to_ascii_lowercase())
            .and_then(|name| self.platform_memory_notifications.get(&name).copied())
            .unwrap_or(self.memory_notifications)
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

    #[test]
    fn reads_review_extras_notifications_and_platform_override() {
        let config = ReviewConfig::parse(
            "display:\n  memory_notifications: false\n  platforms:\n    cli:\n      memory_notifications: verbose\nauxiliary:\n  background_review:\n    max_input_tokens: '250000'\n    extra_tools: [\" propose_shared_memory \", propose_shared_memory, '', 7]\n",
        )
        .unwrap();
        assert_eq!(config.max_input_tokens, Some(250_000));
        assert_eq!(config.extra_tools, vec!["propose_shared_memory".to_owned()]);
        assert_eq!(config.memory_notifications, MemoryNotificationMode::Off);
        assert_eq!(
            config.notification_mode_for(Some("CLI")),
            MemoryNotificationMode::Verbose
        );
        assert_eq!(
            config.notification_mode_for(Some("telegram")),
            MemoryNotificationMode::Off
        );
        assert_eq!(
            ReviewConfig::parse("").unwrap().memory_notifications,
            MemoryNotificationMode::On
        );
    }

    #[test]
    fn malformed_review_extras_fall_back_to_defaults() {
        let config = ReviewConfig::parse(
            "display:\n  memory_notifications: maybe\nauxiliary:\n  background_review:\n    max_input_tokens: nope\n    extra_tools: not-a-list\n",
        )
        .unwrap();
        assert_eq!(config.max_input_tokens, None);
        assert!(config.extra_tools.is_empty());
        assert_eq!(config.memory_notifications, MemoryNotificationMode::On);
    }

    #[test]
    fn reads_defer_mode_and_age_with_upstream_defaults() {
        let defaults = ReviewConfig::parse("").unwrap();
        assert_eq!(defaults.defer, ReviewDeferMode::Auto);
        assert_eq!(defaults.defer_max_age_s, DEFAULT_DEFER_MAX_AGE_S);
        let config = ReviewConfig::parse(
            "auxiliary:\n  background_review:\n    defer: NEVER\n    defer_max_age_s: '120'\n",
        )
        .unwrap();
        assert_eq!(config.defer, ReviewDeferMode::Never);
        assert_eq!(config.defer_max_age_s, 120.0);
        let garbage = ReviewConfig::parse(
            "auxiliary:\n  background_review:\n    defer: sometimes\n    defer_max_age_s: -5\n",
        )
        .unwrap();
        assert_eq!(garbage.defer, ReviewDeferMode::Auto);
        assert_eq!(garbage.defer_max_age_s, DEFAULT_DEFER_MAX_AGE_S);
    }
}
