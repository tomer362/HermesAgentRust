//! Non-interactive drain service-credential auth (`plugins/dashboard_auth/drain` upstream).
//!
//! `HERMES_DASHBOARD_DRAIN_SECRET` provisions a per-agent shared bearer secret for the drain
//! control endpoint. The provider verifies it in constant time and the endpoint is opted into
//! the generic exact-path token-auth seam, so interactive dashboard credentials (cookies,
//! session tokens) never open it and the route is only token-authable while a strong secret is
//! configured. Weak or absent secrets fail closed and leave the route closed.

use std::collections::HashMap;
use std::path::Path;

use subtle::ConstantTimeEq;

use serde_json::{Value, json};

use super::{DashboardState, DashboardTokenProvider, TokenPrincipal, TokenProviderError};

pub(super) const DRAIN_ROUTE_PATH: &str = "/api/gateway/drain";
pub(super) const DEFAULT_MIN_SECRET_CHARS: usize = 43;
const MIN_DISTINCT_CHARS: usize = 16;
const MIN_SHANNON_BITS: f64 = 128.0;

/// Total Shannon entropy (bits) over a string's character distribution (upstream `_shannon_bits`).
fn shannon_bits(value: &str) -> f64 {
    if value.is_empty() {
        return 0.0;
    }
    let chars: Vec<char> = value.chars().collect();
    let total = chars.len() as f64;
    let mut counts: HashMap<char, usize> = HashMap::new();
    for ch in &chars {
        *counts.entry(*ch).or_default() += 1;
    }
    let per_char: f64 = counts
        .values()
        .map(|count| {
            let probability = *count as f64 / total;
            -probability * probability.log2()
        })
        .sum();
    per_char * total
}

/// Human-readable rejection reason if `secret` is too weak, else `None`. The reason never echoes
/// the secret.
pub(super) fn assess_secret_strength(secret: &str, min_chars: usize) -> Option<String> {
    let chars: Vec<char> = secret.chars().collect();
    if chars.is_empty() {
        return Some("secret is empty".to_owned());
    }
    if chars.len() < min_chars {
        return Some(format!(
            "secret too short: {} chars (need >= {min_chars}; use a >=256-bit value, e.g. `python -c \"import secrets; print(secrets.token_urlsafe(32))\"`)",
            chars.len()
        ));
    }
    let mut distinct: Vec<char> = chars.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() < MIN_DISTINCT_CHARS {
        return Some(format!(
            "secret has only {} distinct characters (need >= {MIN_DISTINCT_CHARS}); looks structured/low-entropy",
            distinct.len()
        ));
    }
    let bits = shannon_bits(secret);
    if bits < MIN_SHANNON_BITS {
        return Some(format!(
            "secret entropy too low: {bits:.0} bits (need >= {MIN_SHANNON_BITS:.0}); looks structured/repeated"
        ));
    }
    None
}

#[derive(Clone)]
pub(super) struct DrainSettings {
    pub(super) secret: String,
    pub(super) scope: String,
}

impl std::fmt::Debug for DrainSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DrainSettings")
            .field("scope", &self.scope)
            .field("secret_len", &self.secret.chars().count())
            .finish()
    }
}

fn config_section(root: &Path) -> Value {
    let Ok(raw) = hermes_config::profile_config::read_config(root) else {
        return json!({});
    };
    let Ok(document) = hermes_config::document::parse_document(&raw) else {
        return json!({});
    };
    document
        .get("dashboard")
        .and_then(|dashboard| dashboard.get("drain_auth"))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

/// Resolve `DrainSettings` from the profile env/config view and an injected environment lookup.
/// Absent secret or weak entropy is a fail-closed skip reason.
pub(super) fn settings_from_profile_with_env(
    root: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Result<DrainSettings, String> {
    let secret = env("HERMES_DASHBOARD_DRAIN_SECRET")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    if secret.is_empty() {
        return Err(
            "HERMES_DASHBOARD_DRAIN_SECRET is not set. Set a per-agent >=256-bit secret (e.g. `python -c \"import secrets; print(secrets.token_urlsafe(32))\"`) to enable NAS-driven drain coordination; leave it unset to disable the drain endpoint."
                .to_owned(),
        );
    }
    let section = config_section(root);
    let scope = section
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .unwrap_or("drain")
        .to_owned();
    let min_chars = section
        .get("min_secret_chars")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .map(|value| value as usize)
        .unwrap_or(DEFAULT_MIN_SECRET_CHARS);
    if let Some(reason) = assess_secret_strength(&secret, min_chars) {
        return Err(format!(
            "HERMES_DASHBOARD_DRAIN_SECRET rejected — {reason}. The drain endpoint stays disabled (fail-closed)."
        ));
    }
    Ok(DrainSettings { secret, scope })
}

/// Non-interactive shared-bearer-secret token provider for drain control.
pub(super) struct DrainSecretProvider {
    secret: String,
    scope: String,
}

impl DrainSecretProvider {
    pub(super) fn new(secret: &str, scope: &str) -> Result<Self, String> {
        if let Some(reason) = assess_secret_strength(secret, DEFAULT_MIN_SECRET_CHARS) {
            return Err(format!("drain secret rejected: {reason}"));
        }
        Ok(Self {
            secret: secret.to_owned(),
            scope: if scope.trim().is_empty() {
                "drain".to_owned()
            } else {
                scope.trim().to_owned()
            },
        })
    }
}

impl DashboardTokenProvider for DrainSecretProvider {
    fn name(&self) -> &'static str {
        "drain-secret"
    }

    fn verify_token(&self, token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        if token.is_empty() || token.len() != self.secret.len() {
            return Ok(None);
        }
        if !bool::from(token.as_bytes().ct_eq(self.secret.as_bytes())) {
            return Ok(None);
        }
        Ok(Some(TokenPrincipal {
            provider: "drain-secret",
            subject: "drain-control".to_owned(),
            email: String::new(),
            scopes: vec![self.scope.clone()],
        }))
    }
}

/// Register the drain provider and opt its endpoint into the exact-path token-auth seam.
/// Registration is idempotent-safe: a weak/absent secret leaves the endpoint closed.
pub(super) fn register_provider(
    dashboard: &DashboardState,
    settings: DrainSettings,
) -> Result<(), String> {
    let provider = DrainSecretProvider::new(&settings.secret, &settings.scope)?;
    dashboard.register_token_provider(std::sync::Arc::new(provider));
    dashboard.register_token_route(DRAIN_ROUTE_PATH);
    Ok(())
}

pub(super) fn register_from_profile_with_env(
    dashboard: &DashboardState,
    root: &Path,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let settings = settings_from_profile_with_env(root, env)?;
    register_provider(dashboard, settings)
}

pub(super) fn register_from_profile(dashboard: &DashboardState, root: &Path) -> Result<(), String> {
    register_from_profile_with_env(dashboard, root, |name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRONG: &str = "Xq3v9L2mN7pR4sT8uW1yZ6aB0cD5eFgH2jK7lM9nP3qR6sV8x";

    #[test]
    fn strength_gate_rejects_empty_short_low_distinct_and_low_entropy() {
        assert_eq!(
            assess_secret_strength("", 43).as_deref(),
            Some("secret is empty")
        );
        assert!(
            assess_secret_strength("short", 43)
                .unwrap()
                .contains("secret too short")
        );
        let repeated = "a".repeat(64);
        assert!(
            assess_secret_strength(&repeated, 43)
                .unwrap()
                .contains("distinct characters")
        );
        let alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
        let normal = format!("{alphabet}{alphabet}");
        assert_eq!(assess_secret_strength(&normal, 43), None);
        assert!(assess_secret_strength(STRONG, 43).is_none());
        assert!(assess_secret_strength(STRONG, 1000).is_some());
    }

    #[test]
    fn provider_verifies_constant_time_and_maps_scope() {
        let provider = DrainSecretProvider::new(STRONG, "lifecycle").unwrap();
        assert!(provider.verify_token("").unwrap().is_none());
        assert!(provider.verify_token("wrong").unwrap().is_none());
        let principal = provider.verify_token(STRONG).unwrap().unwrap();
        assert_eq!(principal.provider, "drain-secret");
        assert_eq!(principal.subject, "drain-control");
        assert_eq!(principal.scopes, vec!["lifecycle".to_owned()]);
        assert!(DrainSecretProvider::new("short", "drain").is_err());
    }

    #[test]
    fn settings_respect_env_and_config_knobs_and_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(
            settings_from_profile_with_env(root, |_| None)
                .unwrap_err()
                .contains("HERMES_DASHBOARD_DRAIN_SECRET is not set")
        );
        assert!(
            settings_from_profile_with_env(root, |_| Some("weak".to_owned()))
                .unwrap_err()
                .contains("rejected")
        );
        std::fs::write(
            root.join("config.yaml"),
            "dashboard:\n  drain_auth:\n    scope: lifecycle\n    min_secret_chars: 32\n",
        )
        .unwrap();
        let settings = settings_from_profile_with_env(root, |name| {
            (name == "HERMES_DASHBOARD_DRAIN_SECRET").then(|| format!("{STRONG}  "))
        })
        .unwrap();
        assert_eq!(settings.scope, "lifecycle");
        assert_eq!(settings.secret, STRONG);
        std::fs::write(
            root.join("config.yaml"),
            "dashboard:\n  drain_auth:\n    min_secret_chars: 500\n",
        )
        .unwrap();
        assert!(
            settings_from_profile_with_env(root, |_| Some(STRONG.to_owned()))
                .unwrap_err()
                .contains("too short")
        );
    }

    #[test]
    fn registration_adds_provider_and_exact_drain_token_route() {
        let temp = tempfile::tempdir().unwrap();
        let dashboard = DashboardState::with_token(
            "synthetic-dashboard-token-32-chars".to_owned(),
            false,
            None,
        );
        assert!(register_from_profile_with_env(&dashboard, temp.path(), |_| None).is_err());
        assert!(!dashboard.is_token_route(DRAIN_ROUTE_PATH));
        register_from_profile_with_env(&dashboard, temp.path(), |name| {
            (name == "HERMES_DASHBOARD_DRAIN_SECRET").then(|| STRONG.to_owned())
        })
        .unwrap();
        assert!(dashboard.is_token_route(DRAIN_ROUTE_PATH));
        assert!(!dashboard.is_token_route("/api/gateway/stop"));
        assert_eq!(dashboard.peer_access_contract(), 0);
    }
}
