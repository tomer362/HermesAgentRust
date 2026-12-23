//! Completion-notice policy hooks (`display.background_process_notifications`,
//! `delegation.surface_child_process_notifications`, `terminal.process_wait_auto_notify`).
//!
//! Upstream reads these from the owning profile's effective config at drain/promotion time;
//! values are fail-open: malformed or unknown shapes keep the documented defaults (`concise`,
//! child notices hidden, auto-notify on).

use std::io;

use saphyr::Scalar;
use serde_json::Value;

use crate::yaml::{document_for, field, scalar};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NotificationMode {
    /// Consume completion events without starting a turn (no spurious post-Ctrl+C turn).
    Off,
    /// Default one-line status receipt; the model still gets the full notification.
    #[default]
    Concise,
    /// Full output dump for humans.
    All,
}

impl NotificationMode {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "none" => Self::Off,
            "all" | "verbose" => Self::All,
            "concise" | "true" | "1" | "on" | "" => Self::Concise,
            _ => Self::Concise,
        }
    }

    pub fn parse_value(raw: Option<&Value>) -> Self {
        match raw {
            Some(Value::Bool(false)) => Self::Off,
            Some(Value::Bool(true)) => Self::Concise,
            Some(Value::String(text)) => Self::parse_str(text),
            Some(Value::Number(number)) => {
                if number.as_i64() == Some(0) {
                    Self::Off
                } else {
                    Self::Concise
                }
            }
            _ => Self::Concise,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Concise => "concise",
            Self::All => "all",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionNoticeConfig {
    pub mode: NotificationMode,
    /// `delegation.surface_child_process_notifications` (default false).
    pub surface_child_process_notifications: bool,
    /// `terminal.process_wait_auto_notify` (default true).
    pub process_wait_auto_notify: bool,
}

impl Default for CompletionNoticeConfig {
    fn default() -> Self {
        Self {
            mode: NotificationMode::Concise,
            surface_child_process_notifications: false,
            process_wait_auto_notify: true,
        }
    }
}

fn truthy(node: &saphyr::Yaml<'_>, default: bool) -> bool {
    match scalar(node) {
        Some(Scalar::Boolean(value)) => value,
        Some(Scalar::Integer(value)) => value != 0,
        Some(Scalar::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | ""
        ),
        _ => default,
    }
}

impl CompletionNoticeConfig {
    /// Parse from raw `config.yaml`. Missing or malformed sections keep defaults.
    pub fn parse(document: &str) -> io::Result<Self> {
        let mut config = Self::default();
        let Some(root) = document_for(document)? else {
            return Ok(config);
        };
        if let Some(display) = field(&root, "display").filter(|section| section.is_mapping())
            && let Some(node) = field(display, "background_process_notifications")
        {
            config.mode = match scalar(node) {
                Some(Scalar::Boolean(false)) => NotificationMode::Off,
                Some(Scalar::Boolean(true)) => NotificationMode::Concise,
                Some(Scalar::Integer(0)) => NotificationMode::Off,
                Some(Scalar::Integer(_)) => NotificationMode::Concise,
                Some(Scalar::String(text)) => NotificationMode::parse_str(&text),
                _ => NotificationMode::Concise,
            };
        }
        if let Some(delegation) = field(&root, "delegation").filter(|section| section.is_mapping())
            && let Some(node) = field(delegation, "surface_child_process_notifications")
        {
            config.surface_child_process_notifications = truthy(node, false);
        }
        if let Some(terminal) = field(&root, "terminal").filter(|section| section.is_mapping())
            && let Some(node) = field(terminal, "process_wait_auto_notify")
        {
            config.process_wait_auto_notify = truthy(node, true);
        }
        Ok(config)
    }

    /// Read hooks from an already merged/effective config JSON value (CLI/gateway paths).
    pub fn from_merged_config(config: &Value) -> Self {
        let raw = config
            .get("display")
            .and_then(|display| display.get("background_process_notifications"));
        let mode = NotificationMode::parse_value(raw);
        let surface_child = config
            .get("delegation")
            .and_then(|delegation| delegation.get("surface_child_process_notifications"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let auto_notify = config
            .get("terminal")
            .and_then(|terminal| terminal.get("process_wait_auto_notify"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Self {
            mode,
            surface_child_process_notifications: surface_child,
            process_wait_auto_notify: auto_notify,
        }
    }

    /// Whether background process completions may start a turn (`off` drains without injecting).
    pub fn drives_turns(&self) -> bool {
        self.mode != NotificationMode::Off
    }

    /// Whether a completion can be promised to a caller (`off` suppresses delivery promises).
    pub fn notifications_enabled(&self) -> bool {
        self.mode != NotificationMode::Off
    }

    /// Whether a wait/poll on a silent process should be promoted to `notify_on_complete`.
    pub fn should_auto_promote_wait(&self) -> bool {
        self.process_wait_auto_notify && self.notifications_enabled()
    }

    /// Whether a completion event should surface (or be dropped as child-process noise).
    pub fn should_surface(&self, is_child_process_notification: bool) -> bool {
        !is_child_process_notification || self.surface_child_process_notifications
    }

    /// Subagent results (`async_delegation`) are never muted by `mode: off`; only background
    /// process notifications are.
    pub fn process_wake_allowed(&self, is_async_delegation: bool) -> bool {
        is_async_delegation || self.drives_turns()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_follow_upstream() {
        let config = CompletionNoticeConfig::parse("").unwrap();
        assert_eq!(config.mode, NotificationMode::Concise);
        assert!(!config.surface_child_process_notifications);
        assert!(config.process_wait_auto_notify);
        assert!(config.drives_turns());
        assert!(config.should_auto_promote_wait());

        let merged = CompletionNoticeConfig::from_merged_config(&json!({}));
        assert_eq!(merged, CompletionNoticeConfig::default());
    }

    #[test]
    fn parses_modes_and_boolean_compatibility() {
        let off = CompletionNoticeConfig::parse(
            "display:\n  background_process_notifications: \"OFF\"\n",
        )
        .unwrap();
        assert_eq!(off.mode, NotificationMode::Off);
        assert!(!off.drives_turns());
        assert!(!off.notifications_enabled());
        assert!(!off.should_auto_promote_wait());
        // Subagent results still land in off mode.
        assert!(off.process_wake_allowed(true));
        assert!(!off.process_wake_allowed(false));

        let all =
            CompletionNoticeConfig::parse("display:\n  background_process_notifications: all\n")
                .unwrap();
        assert_eq!(all.mode, NotificationMode::All);
        let boolean_off =
            CompletionNoticeConfig::parse("display:\n  background_process_notifications: false\n")
                .unwrap();
        assert_eq!(boolean_off.mode, NotificationMode::Off);
        let unknown =
            CompletionNoticeConfig::parse("display:\n  background_process_notifications: loud\n")
                .unwrap();
        assert_eq!(unknown.mode, NotificationMode::Concise);
    }

    #[test]
    fn parses_child_surface_and_auto_notify_hooks() {
        let config = CompletionNoticeConfig::parse(
            "display:\n  background_process_notifications: concise\ndelegation:\n  surface_child_process_notifications: true\nterminal:\n  process_wait_auto_notify: false\n",
        )
        .unwrap();
        assert!(config.surface_child_process_notifications);
        assert!(!config.process_wait_auto_notify);
        assert!(!config.should_auto_promote_wait());
        assert!(config.should_surface(true));
        assert!(config.should_surface(false));
        assert!(!CompletionNoticeConfig::default().should_surface(true));

        let merged = CompletionNoticeConfig::from_merged_config(&json!({
            "display": {"background_process_notifications": "all"},
            "delegation": {"surface_child_process_notifications": true},
            "terminal": {"process_wait_auto_notify": false}
        }));
        assert_eq!(merged.mode, NotificationMode::All);
        assert!(merged.surface_child_process_notifications);
        assert!(!merged.process_wait_auto_notify);
    }
}
