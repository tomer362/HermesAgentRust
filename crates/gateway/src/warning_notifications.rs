//! `display.suppress_warning_notifications` policy for delivery notices.
//!
//! Ports the cron-relevant slice of upstream `gateway/warning_notifications.py` and
//! `gateway/display_config.py`: automatic diagnostics (cron failure notices, monitor-source alerts)
//! are suppressed per target platform when the operator opted out, while requested final results
//! are never gated. `display.platforms.<platform>.suppress_warning_notifications` overrides the
//! global `display.suppress_warning_notifications` key. Only an explicit, recognized boolean (or
//! string boolean) opts out; null, malformed blocks and unknown values inherit the lower layer so
//! a typo can never hide diagnostics.

use serde_json::Value;

fn parse_suppress(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn configured_values<'a>(config: &'a Value, platform: &str) -> Vec<&'a Value> {
    let Some(display) = config.get("display").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    let platform_key = platform.trim().to_ascii_lowercase();
    if let Some(overrides) = display
        .get("platforms")
        .and_then(Value::as_object)
        .and_then(|platforms| platforms.get(&platform_key))
        .and_then(Value::as_object)
        .and_then(|entry| entry.get("suppress_warning_notifications"))
        .filter(|value| !value.is_null())
    {
        values.push(overrides);
    }
    if let Some(global) = display
        .get("suppress_warning_notifications")
        .filter(|value| !value.is_null())
    {
        values.push(global);
    }
    values
}

/// Whether warning/diagnostic notifications are allowed on `platform` for this profile config.
pub fn warning_notifications_enabled(config: &Value, platform: &str) -> bool {
    for candidate in configured_values(config, platform) {
        if let Some(suppress) = parse_suppress(candidate) {
            return !suppress;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_enabled_and_recognizes_explicit_opt_out_only() {
        assert!(warning_notifications_enabled(&json!({}), "telegram"));
        assert!(warning_notifications_enabled(
            &json!({"display": null}),
            "telegram"
        ));
        assert!(warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": null}}),
            "telegram"
        ));
        assert!(!warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": true}}),
            "telegram"
        ));
        assert!(!warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": "true"}}),
            "telegram"
        ));
        assert!(warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": false}}),
            "telegram"
        ));
        // A typo or malformed shape never opts out.
        assert!(warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": "typo"}}),
            "telegram"
        ));
        assert!(warning_notifications_enabled(
            &json!({"display": {"suppress_warning_notifications": []}}),
            "telegram"
        ));
        assert!(warning_notifications_enabled(
            &json!({"display": "broken"}),
            "telegram"
        ));
        assert!(warning_notifications_enabled(
            &json!({"display": {"platforms": "broken"}}),
            "telegram"
        ));
    }

    #[test]
    fn per_platform_override_wins_and_unknown_values_inherit_global() {
        let config = json!({
            "display": {
                "suppress_warning_notifications": true,
                "platforms": {
                    "slack": {"suppress_warning_notifications": false},
                    "telegram": {"suppress_warning_notifications": "typo"}
                }
            }
        });
        assert!(warning_notifications_enabled(&config, "slack"));
        assert!(warning_notifications_enabled(&config, "SLACK"));
        // Telegram's malformed override inherits the global opt-out.
        assert!(!warning_notifications_enabled(&config, "telegram"));
        assert!(!warning_notifications_enabled(&config, "discord"));
    }
}
