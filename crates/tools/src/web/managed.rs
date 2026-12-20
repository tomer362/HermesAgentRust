//! Managed Nous Tool Gateway helpers and the profile auth-store probes that back the
//! `xai` and `openai-native` web providers. Mirrors `tools/managed_tool_gateway.py`,
//! `hermes_cli/auth_xai.py::has_xai_credentials` / `resolve_xai_http_credentials` (the
//! cheap, non-refreshing subset) and `plugins/web/openai_native/provider.py`.

use std::path::Path;

use serde_json::Value;

const DEFAULT_GATEWAY_DOMAIN: &str = "nousresearch.com";
const DEFAULT_GATEWAY_SCHEME: &str = "https";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";

/// The profile's `auth.json` (or the global root's when the profile has none).
pub(super) fn read_auth_store(profile: Option<&Path>) -> Option<Value> {
    let path = profile?.join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str(text).ok()
}

fn nonempty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// `peek_nous_access_token`: a cheap token probe, no expiry check and no refresh.
pub(super) fn nous_token(profile: Option<&Path>) -> Option<String> {
    if let Some(explicit) = hermes_config::credentials::secret("TOOL_GATEWAY_USER_TOKEN") {
        return Some(explicit);
    }
    let store = read_auth_store(profile)?;
    let state = store.get("providers")?.get("nous")?;
    if let Some(token) = nonempty(state.get("access_token")) {
        return Some(token);
    }
    let guest = state.get("auth_method").and_then(Value::as_str) == Some("anonymous");
    if guest
        && let Some(token) = nonempty(
            state
                .get("connectors_token")
                .and_then(|t| t.get("access_token")),
        )
    {
        return Some(token);
    }
    None
}

/// `build_vendor_gateway_url`: `<VENDOR>_GATEWAY_URL` else `<scheme>://<vendor>-gateway.<domain>`.
pub(super) fn gateway_url(vendor: &str) -> String {
    let env_name = format!("{}_GATEWAY_URL", vendor.to_uppercase().replace('-', "_"));
    if let Some(explicit) = hermes_config::credentials::secret(&env_name) {
        return explicit.trim_end_matches('/').to_owned();
    }
    let scheme = hermes_config::credentials::secret("TOOL_GATEWAY_SCHEME")
        .map(|value| value.trim().to_lowercase())
        .filter(|value| matches!(value.as_str(), "http" | "https"))
        .unwrap_or_else(|| DEFAULT_GATEWAY_SCHEME.to_owned());
    let domain = hermes_config::credentials::secret("TOOL_GATEWAY_DOMAIN")
        .map(|value| value.trim().trim_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_GATEWAY_DOMAIN.to_owned());
    format!("{scheme}://{vendor}-gateway.{domain}")
}

/// Pin an xAI inference base URL to HTTPS on `x.ai` / `*.x.ai`; warn and fall back
/// rather than send an OAuth bearer off-origin.
pub(super) fn validate_xai_base_url(candidate: &str, fallback: &str) -> String {
    let candidate = candidate.trim().trim_end_matches('/');
    if candidate.is_empty() {
        return fallback.to_owned();
    }
    if candidate.contains('\\') || candidate.contains('@') {
        return fallback.to_owned();
    }
    let Ok(parsed) = reqwest::Url::parse(candidate) else {
        return fallback.to_owned();
    };
    let host = parsed.host_str().unwrap_or_default().to_lowercase();
    let on_origin = host == "x.ai" || host.ends_with(".x.ai");
    if parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && on_origin
    {
        candidate.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn xai_base_override() -> String {
    hermes_config::credentials::secret("HERMES_XAI_BASE_URL")
        .or_else(|| hermes_config::credentials::secret("XAI_BASE_URL"))
        .unwrap_or_default()
}

/// `(api_key, base_url, is_oauth)` resolved without network I/O or token refresh.
pub(super) fn xai_credentials(profile: Option<&Path>) -> (Option<String>, Option<String>, bool) {
    let override_url = xai_base_override();
    let default_base = validate_xai_base_url(&override_url, DEFAULT_XAI_BASE_URL);
    if let Some(store) = read_auth_store(profile) {
        if let Some(state) = store.get("providers").and_then(|p| p.get("xai-oauth"))
            && let Some(token) = nonempty(state.get("tokens").and_then(|t| t.get("access_token")))
        {
            return (Some(token), Some(default_base), true);
        }
        if let Some(entries) = store
            .get("credential_pool")
            .and_then(|p| p.get("xai-oauth"))
            .and_then(Value::as_array)
        {
            for entry in entries {
                if entry.get("last_status").and_then(Value::as_str) == Some("dead") {
                    continue;
                }
                if let Some(token) = nonempty(entry.get("access_token")) {
                    let row_base = entry
                        .get("base_url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let row_base = validate_xai_base_url(row_base, DEFAULT_XAI_BASE_URL);
                    let base = validate_xai_base_url(&override_url, &row_base);
                    return (Some(token), Some(base), true);
                }
            }
        }
    }
    match hermes_config::credentials::secret("XAI_API_KEY") {
        Some(key) => (Some(key), Some(default_base), false),
        None => (None, Some(default_base), false),
    }
}

/// `plugins/web/openai_native/provider.py::has_codex_credentials`.
pub(super) fn has_codex_credentials(profile: Option<&Path>) -> bool {
    let Some(store) = read_auth_store(profile) else {
        return false;
    };
    if nonempty(
        store
            .get("providers")
            .and_then(|p| p.get("openai-codex"))
            .and_then(|p| p.get("tokens"))
            .and_then(|t| t.get("access_token")),
    )
    .is_some()
    {
        return true;
    }
    store
        .get("credential_pool")
        .and_then(|p| p.get("openai-codex"))
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| nonempty(entry.get("access_token")).is_some())
        })
}
