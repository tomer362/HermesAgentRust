//! Per-profile secret-redaction preferences (`security.redact_secrets`,
//! `security.redact_phone_numbers`, and the `HERMES_REDACT_SECRETS` env bridge).
//!
//! Mirrors the profile-scoped policy resolution of upstream `agent/redact.py`: the profile's
//! `.env` (or launch environment) `HERMES_REDACT_SECRETS` wins over `security.redact_secrets`,
//! and an absent/unreadable value keeps the secure default (redaction on). Reading is pure and
//! per-profile, so a multiplexed process can apply each routed profile's own policy.

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::credentials::ProfileEnv;
use crate::document;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RedactionPolicy {
    pub redact_secrets: bool,
    pub redact_phone_numbers: bool,
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self {
            redact_secrets: true,
            redact_phone_numbers: true,
        }
    }
}

fn env_enabled(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

impl RedactionPolicy {
    /// Resolve the policy for one profile root. `HERMES_REDACT_SECRETS` (profile `.env` first,
    /// process env fallback, like upstream's launch bridge) overrides config
    /// `security.redact_secrets`; unreadable/absent config keeps defaults.
    pub fn for_profile(root: &Path) -> Self {
        let source = fs::read_to_string(root.join("config.yaml")).unwrap_or_default();
        let merged = document::merged_config_for_profile(root, &source).unwrap_or_else(|_| {
            document::parse_document(&source).unwrap_or_else(|_| Value::Object(Default::default()))
        });
        let config_secret = document::get_path(&merged, "security.redact_secrets")
            .ok()
            .flatten()
            .and_then(Value::as_bool);
        let config_phone = document::get_path(&merged, "security.redact_phone_numbers")
            .ok()
            .flatten()
            .and_then(Value::as_bool);
        let env_secret =
            ProfileEnv::load(root).resolve("HERMES_REDACT_SECRETS", |key| std::env::var(key).ok());
        Self::resolve(env_secret.as_deref(), config_secret, config_phone)
    }

    /// Pure policy resolution for tests and callers that already loaded the pieces.
    pub fn resolve(
        env_secret: Option<&str>,
        config_secret: Option<bool>,
        config_phone: Option<bool>,
    ) -> Self {
        let redact_secrets = match env_secret {
            Some(raw) => env_enabled(raw),
            None => config_secret.unwrap_or(true),
        };
        Self {
            redact_secrets,
            redact_phone_numbers: config_phone.unwrap_or(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_bridge_wins_over_config_and_defaults_stay_secure() {
        assert!(RedactionPolicy::resolve(None, None, None).redact_secrets);
        assert!(!RedactionPolicy::resolve(None, Some(false), None).redact_secrets);
        assert!(!RedactionPolicy::resolve(Some("false"), Some(true), None).redact_secrets);
        assert!(RedactionPolicy::resolve(Some("YES"), Some(false), None).redact_secrets);
        assert!(!RedactionPolicy::resolve(None, None, Some(false)).redact_phone_numbers);
    }

    #[test]
    fn profile_resolution_reads_config_and_profile_env_without_process_leakage() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path();
        fs::write(
            profile.join("config.yaml"),
            "security:\n  redact_secrets: false\n  redact_phone_numbers: false\n",
        )
        .unwrap();
        let policy = RedactionPolicy::for_profile(profile);
        assert!(!policy.redact_secrets);
        assert!(!policy.redact_phone_numbers);

        fs::write(profile.join(".env"), "HERMES_REDACT_SECRETS=true\n").unwrap();
        let policy = RedactionPolicy::for_profile(profile);
        assert!(policy.redact_secrets, "profile .env overrides config");
        assert!(!policy.redact_phone_numbers);

        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            other.join("config.yaml"),
            "security:\n  redact_secrets: true\n",
        )
        .unwrap();
        assert!(RedactionPolicy::for_profile(&other).redact_secrets);
    }
}
