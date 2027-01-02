//! Managed Nous Tool Gateway helpers and the profile auth-store probes that back the
//! `xai` and `openai-native` web providers. Mirrors `tools/managed_tool_gateway.py`,
//! `hermes_cli/auth_xai.py::has_xai_credentials` / `resolve_xai_http_credentials` (the
//! cheap, non-refreshing subset) and `plugins/web/openai_native/provider.py`.

use std::path::Path;

use hermes_providers::pool::{Pool, Strategy};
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

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `nous.guest` (default `true`): a guest identity is invisible to gateway/managed routes when
/// guests are switched off. An unreadable/malformed config fails closed like upstream's
/// `guest_allowed`, except when no profile is given (fixed test/embed settings).
pub(crate) fn guest_allowed(profile: Option<&Path>) -> bool {
    let Some(profile) = profile else {
        return true;
    };
    let Ok(raw) = crate::profile_config::read_config(profile) else {
        return false;
    };
    let Ok(config) = hermes_config::document::parse_document(&raw) else {
        return false;
    };
    let Some(nous) = config.get("nous") else {
        return true;
    };
    match nous.as_object() {
        None => true,
        Some(object) => object.get("guest").is_none_or(truthy),
    }
}

/// The profile's Nous identity state, split into the outbound gateway bearer and the portal
/// account snapshot token (`get_nous_portal_account_info` / `peek_nous_access_token`).
#[derive(Clone, Debug, Default)]
pub(crate) struct NousState {
    /// `TOOL_GATEWAY_USER_TOKEN` override or the stored account token; used by free fast search.
    pub(crate) token: Option<String>,
    /// The stored logged-in account token only (no override); used for entitlement checks.
    pub(crate) account_token: Option<String>,
    /// The `providers.nous` block, for its `portal_base_url`.
    pub(crate) portal_state: Option<Value>,
}

pub(crate) fn nous_state(profile: Option<&Path>) -> NousState {
    let explicit = hermes_config::credentials::secret("TOOL_GATEWAY_USER_TOKEN");
    let portal_state = read_auth_store(profile)
        .and_then(|store| store.get("providers").and_then(|p| p.get("nous")).cloned());
    let account_token = portal_state.as_ref().and_then(|state| {
        let guest = state.get("auth_method").and_then(Value::as_str) == Some("anonymous");
        if guest && !guest_allowed(profile) {
            return None;
        }
        if let Some(token) = nonempty(state.get("access_token")) {
            return Some(token);
        }
        if guest {
            return nonempty(
                state
                    .get("connectors_token")
                    .and_then(|token| token.get("access_token")),
            );
        }
        None
    });
    let token = explicit.or_else(|| account_token.clone());
    NousState {
        token,
        account_token,
        portal_state,
    }
}

/// `peek_nous_access_token`: a cheap token probe, no expiry check and no refresh.
pub(super) fn nous_token(profile: Option<&Path>) -> Option<String> {
    nous_state(profile).token
}

/// `build_vendor_gateway_url`: `<VENDOR>_GATEWAY_URL` else `<scheme>://<vendor>-gateway.<domain>`.
pub(crate) fn gateway_url(vendor: &str) -> String {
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
///
/// OAuth resolution goes through the credential pool (`load_pool("xai-oauth").select()`):
/// stored `credential_pool_strategies.xai-oauth` (`round_robin`, `least_used`, `fill_first`),
/// priority order, exhausted-cooldown skips and dead-row pruning all apply, and the singleton is
/// seeded into the pool on load. When no OAuth credential is usable, `XAI_API_KEY` is returned
/// with `is_oauth = false` (never refreshable).
pub(super) fn xai_credentials(profile: Option<&Path>) -> (Option<String>, Option<String>, bool) {
    let override_url = xai_base_override();
    let default_base = validate_xai_base_url(&override_url, DEFAULT_XAI_BASE_URL);
    let env = |name: &str| hermes_config::credentials::secret(name);
    if let Some(profile) = profile {
        let strategy = Strategy::for_profile(profile, "xai-oauth");
        if let Ok(mut pool) = Pool::load_with_env(profile, "xai-oauth", strategy, &env)
            && let Ok(Some(entry)) = pool.select(hermes_providers::pool::now())
        {
            let token = entry.runtime_key().trim();
            if !token.is_empty() {
                let row_base = entry
                    .runtime_base_url("xai-oauth")
                    .unwrap_or_else(|| DEFAULT_XAI_BASE_URL.to_owned());
                let row_base = validate_xai_base_url(&row_base, DEFAULT_XAI_BASE_URL);
                let base = validate_xai_base_url(&override_url, &row_base);
                return (Some(token.to_owned()), Some(base), true);
            }
        }
    }
    match env("XAI_API_KEY") {
        Some(key) => (Some(key), Some(default_base), false),
        None => (None, Some(default_base), false),
    }
}

/// Force-refresh the xAI OAuth credential that issued `stale_token` after a 401, mirroring
/// `resolve_xai_http_credentials(force_refresh=True, api_key_hint=stale)`:
/// - find the pool row (or seeded singleton) whose runtime key matches the rejected bearer,
/// - refresh it once with the persisted cross-process auth lock (`refresh_credential_for_root`),
/// - on success store the rotated row in the pool and return the new bearer,
/// - on failure quarantine/bench that row and fall through to the next healthy pool entry
///   (`try_refresh_matching` then `pool.select()`).
///
/// `XAI_API_KEY` credentials never come through here (`Settings::xai_oauth` is false).
pub(super) async fn refresh_xai_token(profile: &Path, stale_token: &str) -> Option<String> {
    use hermes_providers::oauth::store;
    use hermes_providers::oauth::xai as xai_oauth;
    use hermes_providers::pool::{FAILURE_REASON_AUTH, Failure};
    let stale = stale_token.trim();
    if stale.is_empty() {
        return None;
    }
    let env = |name: &str| hermes_config::credentials::secret(name);
    let strategy = Strategy::for_profile(profile, "xai-oauth");
    let target = Pool::load_with_env(profile, "xai-oauth", strategy, &env)
        .ok()
        .and_then(|pool| {
            pool.entries()
                .iter()
                .filter(|entry| entry.last_status.as_deref() != Some("dead"))
                .find(|entry| {
                    entry.runtime_key().trim() == stale || entry.access_token.trim() == stale
                })
                .cloned()
        });
    if let Some(previous) = target {
        return match hermes_providers::oauth::refresh_credential_for_root(Some(profile), &previous)
            .await
        {
            Ok(updated) => {
                let token = updated.access_token.trim().to_owned();
                if token.is_empty() || token == stale {
                    return None;
                }
                if let Ok(mut pool) = Pool::load_with_env(profile, "xai-oauth", strategy, &env) {
                    let _ = pool.update(&updated);
                }
                Some(token)
            }
            Err(error) => {
                let failure = Failure {
                    status: Some(401),
                    reason: error.code.clone(),
                    message: Some(error.message.clone()),
                    reset_at: None,
                    dead: error.terminal,
                    failure_reason: Some(FAILURE_REASON_AUTH.to_owned()),
                    model: None,
                    model_scoped: false,
                };
                let rotated = Pool::load_with_env(profile, "xai-oauth", strategy, &env)
                    .ok()
                    .and_then(|mut pool| {
                        pool.mark_exhausted_and_rotate(
                            &previous.id,
                            &failure,
                            hermes_providers::pool::now(),
                        )
                        .ok()
                        .flatten()
                    });
                rotated
                    .map(|next| next.runtime_key().trim().to_owned())
                    .filter(|token| !token.is_empty() && token != stale)
            }
        };
    }
    // Legacy/fallback path: a provider singleton that was not seeded into the pool (e.g. an
    // install with no pool rows yet, or suppressed rows). Keep the peer-rotation adoption rule.
    let document = store::read_document(profile).ok()?;
    let state = document
        .get("providers")
        .and_then(|providers| providers.get("xai-oauth"))
        .and_then(xai_oauth::credential_from_state)?;
    if state.access_token.trim() != stale {
        let token = state.access_token.trim();
        return (!token.is_empty()).then(|| token.to_owned());
    }
    let updated = hermes_providers::oauth::refresh_credential_for_root(Some(profile), &state)
        .await
        .ok()?;
    let token = updated.access_token.trim();
    (!token.is_empty() && token != stale).then(|| token.to_owned())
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
