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

/// Force-refresh an OAuth xAI token after a 401 and persist the rotated credential.
/// Mirrors `resolve_xai_http_credentials(force_refresh=True, api_key_hint=...)`: tries the
/// profile's `providers.xai-oauth` singleton, then a matching `credential_pool.xai-oauth` row.
/// Returns the new bearer token, or `None` when refresh is unavailable/failed/unchanged.
pub(super) async fn refresh_xai_token(profile: &Path, stale_token: &str) -> Option<String> {
    use hermes_providers::oauth::store;
    use hermes_providers::oauth::xai as xai_oauth;
    let stale = stale_token.trim();
    if stale.is_empty() {
        return None;
    }
    let document = store::read_document(profile).ok()?;
    if let Some(state) = document
        .get("providers")
        .and_then(|providers| providers.get("xai-oauth"))
        .and_then(xai_oauth::credential_from_state)
    {
        if state.access_token.trim() != stale {
            // Another refresh already rotated the singleton; reuse it without a second grant.
            let token = state.access_token.trim();
            return (!token.is_empty()).then(|| token.to_owned());
        }
        let updated = xai_oauth::refresh_credential(&state).await.ok()?;
        let token = updated.access_token.trim();
        if token.is_empty() || token == stale {
            return None;
        }
        if xai_oauth::update_provider_state(profile, &state, &updated).is_err() {
            return None;
        }
        return Some(token.to_owned());
    }
    let entries = document
        .get("credential_pool")
        .and_then(|pools| pools.get("xai-oauth"))
        .and_then(Value::as_array)?;
    let mut matched = None;
    for entry in entries {
        if entry.get("last_status").and_then(Value::as_str) == Some("dead") {
            continue;
        }
        let Ok(credential) =
            serde_json::from_value::<hermes_providers::pool::Credential>(entry.clone())
        else {
            continue;
        };
        if credential.access_token.trim() == stale {
            matched = Some(credential);
            break;
        }
    }
    let previous = matched?;
    let updated = xai_oauth::refresh_credential(&previous).await.ok()?;
    let token = updated.access_token.trim();
    if token.is_empty() || token == stale {
        return None;
    }
    let _lock = hermes_providers::auth_store::AuthStoreLock::acquire(profile).ok();
    let mut document = store::read_document(profile).ok()?;
    let rows = document
        .get_mut("credential_pool")
        .and_then(|pools| pools.get_mut("xai-oauth"))
        .and_then(Value::as_array_mut)?;
    let entry = rows.iter_mut().find(|entry| {
        entry.get("id").and_then(Value::as_str) == Some(previous.id.as_str())
            || entry.get("access_token").and_then(Value::as_str) == Some(stale)
    })?;
    let replacement = serde_json::to_value(&updated).ok()?;
    if let (Some(target), Some(source)) = (entry.as_object_mut(), replacement.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    } else {
        *entry = replacement.clone();
    }
    if let Some(refresh) = updated
        .refresh_token
        .as_ref()
        .or(previous.refresh_token.as_ref())
        && let Some(target) = entry.as_object_mut()
    {
        target.insert("refresh_token".to_owned(), Value::String(refresh.clone()));
    }
    store::write_document(profile, &document).ok()?;
    Some(token.to_owned())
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
