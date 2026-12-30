//! Nous Portal provider-state persistence: the per-profile `providers.nous` singleton and the
//! cross-profile shared store (`<state-root>/shared/nous_auth.json`), as upstream
//! `hermes_cli/auth_nous.py`.
//!
//! The shared store holds only the long-lived OAuth grant (never the volatile `agent_key` or a
//! profile's label) so another profile can rehydrate a session with one refresh instead of a new
//! device-code login. Writes are atomic with owner-only permissions; failures are reported as a
//! warning but never undo the profile-local login. Expiry metadata follows upstream: a Portal
//! `refresh_token_expires_in` horizon wins, else 30 days after the device-code approval.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::store::{self, ActiveMode};
use super::{AuthError, DEFAULT_NOUS_CLIENT_ID, DEFAULT_NOUS_PORTAL_URL, DEFAULT_NOUS_SCOPE};
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const PROVIDER: &str = "nous";
pub const SHARED_STORE_FILENAME: &str = "nous_auth.json";
pub const DEVICE_CODE_SOURCE: &str = "device_code";
pub const GRANT_LIFETIME_DAYS: i64 = 30;
pub const GRANT_EXPIRY_WARN_SECONDS: f64 = 3.0 * 24.0 * 3600.0;
pub const ENV_SHARED_AUTH_DIR: &str = "HERMES_SHARED_AUTH_DIR";
const MAX_REFRESH_HORIZON_SECONDS: f64 = 10.0 * 366.0 * 86400.0;

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn extra_text(credential: &Credential, key: &str) -> Option<String> {
    credential
        .extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Whether a `providers.nous` block is the anonymous free tier rather than an account login.
pub fn is_guest_state(state: &Value) -> bool {
    text_field(state, "auth_method").as_deref() == Some("anonymous")
}

/// The shared store directory: `HERMES_SHARED_AUTH_DIR`, else `<launch-state-root>/shared`.
/// Named profile roots (`<state>/profiles/<name>`) resolve to the launch state root so all
/// profiles share one store; a classic root (`<state>`) is its own launch root.
pub fn shared_auth_dir(profile_root: &Path) -> PathBuf {
    if let Some(dir) = hermes_config::credentials::secret(ENV_SHARED_AUTH_DIR) {
        return PathBuf::from(dir);
    }
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
        && let Some(root) = profile_root.parent().and_then(Path::parent)
    {
        return root.join("shared");
    }
    profile_root.join("shared")
}

/// The shared Nous OAuth store file.
pub fn shared_store_path(profile_root: &Path) -> PathBuf {
    shared_auth_dir(profile_root).join(SHARED_STORE_FILENAME)
}

/// Read the shared OAuth state when it carries usable token material.
pub fn read_shared_state(profile_root: &Path) -> Option<Value> {
    let path = shared_store_path(profile_root);
    let text = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    if !value.is_object() {
        return None;
    }
    let anon = text_field(&value, "anon_token");
    let tokens = text_field(&value, "access_token").is_some()
        && text_field(&value, "refresh_token").is_some();
    (anon.is_some() || tokens).then_some(value)
}

/// Remove the shared store (missing file is fine).
pub fn clear_shared_state(profile_root: &Path) {
    let _ = fs::remove_file(shared_store_path(profile_root));
}

fn timestamp(value: Option<String>) -> Option<f64> {
    let text = value?;
    chrono::DateTime::parse_from_rfc3339(&text.replace(' ', "T"))
        .ok()
        .map(|at| at.timestamp_millis() as f64 / 1000.0)
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut decoded = Vec::new();
    for byte in payload.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push((buffer >> bits) as u8);
        }
    }
    serde_json::from_slice(&decoded).ok()
}

/// Order two states by issuance: JWT `iat`, then `obtained_at`, then expiry.
/// `1` means `a` is newer, `-1` older, `0` tied/unstamped.
fn state_order(a: &Value, b: &Value) -> i32 {
    let iat = |state: &Value| {
        text_field(state, "access_token")
            .and_then(|token| jwt_claims(&token))
            .and_then(|claims| claims.get("iat").and_then(Value::as_f64))
    };
    let obtained = |state: &Value| timestamp(text_field(state, "obtained_at"));
    let expires = |state: &Value| timestamp(text_field(state, "expires_at"));
    let left = (iat(a), obtained(a), expires(a));
    let right = (iat(b), obtained(b), expires(b));
    let left_key = left.0.or(left.1).or(left.2);
    let right_key = right.0.or(right.1).or(right.2);
    match (left_key, right_key) {
        (Some(x), Some(y)) if x > y => 1,
        (Some(x), Some(y)) if x < y => -1,
        _ => 0,
    }
}

fn identity(state: &Value) -> (&'static str, Option<String>) {
    if is_guest_state(state) {
        return ("guest", text_field(state, "anon_token"));
    }
    let subject = text_field(state, "access_token")
        .and_then(|token| jwt_claims(&token))
        .and_then(|claims| text_field(&claims, "sub"));
    ("account", subject)
}

fn shared_shape(source: &Value) -> Value {
    let copy = |key: &str| source.get(key).filter(|value| !value.is_null()).cloned();
    let mut map = Map::new();
    for key in [
        "access_token",
        "refresh_token",
        "token_type",
        "scope",
        "client_id",
        "portal_base_url",
        "inference_base_url",
        "obtained_at",
        "expires_at",
        "expires_in",
        "grant_obtained_at",
        "refresh_expires_at",
        "auth_method",
        "account_tier",
        "anon_token",
        "user_id",
        "org_id",
    ] {
        if let Some(value) = copy(key) {
            map.insert(key.to_owned(), value);
        }
    }
    map.entry("token_type".to_owned())
        .or_insert_with(|| json!("Bearer"));
    map.entry("scope".to_owned())
        .or_insert_with(|| json!(DEFAULT_NOUS_SCOPE));
    map.entry("client_id".to_owned())
        .or_insert_with(|| json!(DEFAULT_NOUS_CLIENT_ID));
    map.entry("portal_base_url".to_owned())
        .or_insert_with(|| json!(DEFAULT_NOUS_PORTAL_URL));
    map.entry("_schema".to_owned()).or_insert_with(|| json!(1));
    Value::Object(map)
}

/// Persist a minimal OAuth copy to the shared store (`_write_shared_nous_state`).
/// `renewal` keeps another identity's entry beside it under `renewal` and never rolls the
/// same identity back to an older token pair. Best-effort callers warn on the error.
pub fn write_shared_state(profile_root: &Path, state: &Value, renewal: bool) -> io::Result<()> {
    let has_refresh =
        text_field(state, "refresh_token").is_some() && text_field(state, "access_token").is_some();
    let has_guest = text_field(state, "anon_token").is_some();
    if !has_refresh && !has_guest {
        return Ok(());
    }
    let path = shared_store_path(profile_root);
    let held = read_shared_state(profile_root);
    let mut shared = shared_shape(state);
    shared["updated_at"] = json!(chrono::Utc::now().to_rfc3339());
    if let Some(held) = held.as_ref() {
        let same = identity(held) == identity(state);
        if renewal && !same {
            let mut combined = held.as_object().cloned().unwrap_or_default();
            combined.insert("renewal".to_owned(), shared);
            shared = Value::Object(combined);
        } else {
            if renewal && same && state_order(held, state) == 1 {
                return Ok(());
            }
            if same && let Some(previous) = held.get("renewal").cloned() {
                shared["renewal"] = previous;
            }
        }
    }
    store::write_private_json(&path, &shared)
}

/// The `providers.nous` singleton built from a pool credential.
pub fn provider_state_from_credential(credential: &Credential) -> Value {
    let mut state = Map::new();
    state.insert(
        "access_token".to_owned(),
        Value::String(credential.access_token.clone()),
    );
    if let Some(refresh) = credential
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        state.insert(
            "refresh_token".to_owned(),
            Value::String(refresh.to_owned()),
        );
    }
    let token_type = extra_text(credential, "token_type").unwrap_or_else(|| "Bearer".to_owned());
    state.insert("token_type".to_owned(), Value::String(token_type));
    let scope = extra_text(credential, "scope").unwrap_or_else(|| DEFAULT_NOUS_SCOPE.to_owned());
    state.insert("scope".to_owned(), Value::String(scope));
    let client_id =
        extra_text(credential, "client_id").unwrap_or_else(|| DEFAULT_NOUS_CLIENT_ID.to_owned());
    state.insert("client_id".to_owned(), Value::String(client_id));
    let portal = extra_text(credential, "portal_base_url")
        .unwrap_or_else(|| DEFAULT_NOUS_PORTAL_URL.to_owned());
    state.insert("portal_base_url".to_owned(), Value::String(portal));
    if let Some(url) = credential
        .inference_base_url
        .clone()
        .or_else(|| credential.base_url.clone())
        .filter(|url| !url.trim().is_empty())
    {
        state.insert("inference_base_url".to_owned(), Value::String(url));
    }
    for key in [
        "obtained_at",
        "expires_in",
        "grant_obtained_at",
        "refresh_expires_at",
        "agent_key_id",
        "agent_key_expires_in",
        "agent_key_reused",
        "agent_key_obtained_at",
    ] {
        if let Some(value) = credential.extra.get(key).filter(|value| !value.is_null()) {
            state.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(agent_key) = credential
        .agent_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        state.insert("agent_key".to_owned(), Value::String(agent_key.to_owned()));
        if let Some(expires_at) = credential
            .extra
            .get("agent_key_expires_at")
            .filter(|value| !value.is_null())
            .cloned()
            .or_else(|| {
                credential
                    .expires_at
                    .clone()
                    .filter(|value| !value.is_empty())
                    .map(Value::String)
            })
        {
            state.insert("agent_key_expires_at".to_owned(), expires_at);
        }
    }
    if credential.extra.get("obtained_at").is_none()
        && let Some(refreshed) = credential.last_refresh.clone()
    {
        state.insert("obtained_at".to_owned(), Value::String(refreshed));
    }
    if let Some(expires_at) = credential.expires_at.clone() {
        state.insert("expires_at".to_owned(), Value::String(expires_at));
    }
    if !credential.label.trim().is_empty() {
        state.insert(
            "label".to_owned(),
            Value::String(credential.label.trim().to_owned()),
        );
    }
    Value::Object(state)
}

/// Save the per-profile singleton and mirror the grant to the shared store. Shared-store
/// failures are a warning only: the profile-local login still landed.
pub fn save_login_state(
    profile_root: &Path,
    credential: &Credential,
    active: ActiveMode,
) -> io::Result<()> {
    let state = provider_state_from_credential(credential);
    store::save_provider_state(profile_root, PROVIDER, &state, active)?;
    if let Err(error) = write_shared_state(profile_root, &state, false) {
        eprintln!("warning: failed to write shared Nous auth store: {error}");
    }
    Ok(())
}

/// Update the singleton and shared store after a refresh when the existing singleton belongs to
/// the same account (or was absent for a `device_code` credential). Returns whether the
/// singleton was written.
pub fn update_provider_state(
    profile_root: &Path,
    previous: &Credential,
    updated: &Credential,
) -> io::Result<bool> {
    let existing = store::load_provider_state(profile_root, PROVIDER);
    let same = existing.as_ref().is_none_or(|state| {
        is_guest_state(state)
            || text_field(state, "access_token").as_deref() == Some(previous.access_token.trim())
            || text_field(state, "refresh_token").as_deref()
                == previous.refresh_token.as_deref().map(str::trim)
            || previous.source == DEVICE_CODE_SOURCE
    });
    if !same || (existing.is_none() && previous.source != DEVICE_CODE_SOURCE) {
        return Ok(false);
    }
    let mut state = existing
        .as_ref()
        .filter(|state| !is_guest_state(state))
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let fresh = provider_state_from_credential(updated);
    if let Some(fresh) = fresh.as_object() {
        for (key, value) in fresh {
            state.insert(key.clone(), value.clone());
        }
    }
    if let Some(label) = state.get("label").cloned()
        && label.as_str().is_none_or(|text| text.trim().is_empty())
    {
        state.remove("label");
    }
    state.remove("last_auth_error");
    let state = Value::Object(state);
    store::save_provider_state(profile_root, PROVIDER, &state, ActiveMode::Keep)?;
    if let Err(error) = write_shared_state(profile_root, &state, true) {
        eprintln!("warning: failed to write shared Nous auth store: {error}");
    }
    Ok(true)
}

/// A refreshable pool credential reconstructed from `providers.nous` (`_pool_first` state fallback).
pub fn credential_from_state(state: &Value) -> Option<Credential> {
    if is_guest_state(state) {
        return None;
    }
    let access = text_field(state, "access_token")?;
    let refresh = text_field(state, "refresh_token");
    let base = text_field(state, "inference_base_url").or_else(|| text_field(state, "base_url"));
    let label = text_field(state, "label").unwrap_or_else(|| "nous".to_owned());
    let mut credential = Credential::api_key(label, access, base.clone());
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = DEVICE_CODE_SOURCE.to_owned();
    credential.refresh_token = refresh;
    credential.inference_base_url = base.clone();
    credential.base_url = base;
    credential.agent_key = text_field(state, "agent_key");
    credential.expires_at = text_field(state, "expires_at");
    credential.last_refresh = text_field(state, "obtained_at");
    for key in [
        "portal_base_url",
        "client_id",
        "scope",
        "token_type",
        "obtained_at",
        "expires_in",
        "grant_obtained_at",
        "refresh_expires_at",
        "agent_key_id",
        "agent_key_expires_at",
        "agent_key_expires_in",
        "agent_key_reused",
        "agent_key_obtained_at",
    ] {
        if let Some(value) = state.get(key).filter(|value| !value.is_null()) {
            credential.extra.insert(key.to_owned(), value.clone());
        }
    }
    credential
        .extra
        .insert("provider".to_owned(), Value::String(PROVIDER.to_owned()));
    Some(credential)
}

/// `nous_grant_expires_at`: the Portal's refresh-session horizon, else 30 days from the approval.
pub fn grant_expires_at(state: &Value) -> Option<String> {
    if let Some(horizon) = text_field(state, "refresh_expires_at")
        && timestamp(Some(horizon.clone())).is_some()
    {
        return Some(horizon);
    }
    let approved = timestamp(text_field(state, "grant_obtained_at"))?;
    chrono::DateTime::from_timestamp(approved as i64 + GRANT_LIFETIME_DAYS * 24 * 3600, 0)
        .map(|at| at.to_rfc3339())
}

/// Whether the device-code grant expires (or expired) inside the three-day warning window.
pub fn grant_expiring(state: &Value) -> bool {
    grant_expires_at(state)
        .and_then(|text| timestamp(Some(text)))
        .is_some_and(|deadline| {
            deadline
                <= chrono::Utc::now().timestamp_millis() as f64 / 1000.0 + GRANT_EXPIRY_WARN_SECONDS
        })
}

/// Rehydrate a credential from the shared store by forcing a refresh. A terminal refresh failure
/// clears the shared store; transient failures keep it.
pub async fn import_shared_credential(
    profile_root: &Path,
    timeout_seconds: f64,
) -> Result<Credential, AuthError> {
    let shared = read_shared_state(profile_root)
        .ok_or_else(|| AuthError::new("No shared Nous OAuth credentials found."))?;
    if is_guest_state(&shared) || grant_expiring(&shared) {
        return Err(AuthError::new(
            "Shared Nous credentials are not importable for an account login.",
        ));
    }
    let previous = credential_from_state(&shared)
        .ok_or_else(|| AuthError::new("Shared Nous credentials are missing token fields."))?;
    let refresh = previous
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| AuthError::new("Shared Nous credentials have no refresh token."))?;
    let portal = extra_text(&previous, "portal_base_url")
        .unwrap_or_else(|| DEFAULT_NOUS_PORTAL_URL.to_owned());
    let client_id =
        extra_text(&previous, "client_id").unwrap_or_else(|| DEFAULT_NOUS_CLIENT_ID.to_owned());
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        15.0
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs_f64(seconds))
        .build()
        .map_err(|error| AuthError::new(error.without_url().to_string()))?;
    let tokens = match super::refresh_access_token(&client, &portal, &client_id, refresh).await {
        Ok(tokens) => tokens,
        Err(error) => {
            if error.terminal {
                clear_shared_state(profile_root);
            }
            return Err(error);
        }
    };
    let mut updated = previous;
    super::apply_tokens(&mut updated, &tokens);
    if updated.label.trim().is_empty() {
        updated.label = "nous-oauth-1".to_owned();
    }
    // The import is a renewal of the shared grant, not a fresh approval: keep the old
    // grant_obtained_at and rotate the shared copy under `renewal`.
    let state = provider_state_from_credential(&updated);
    if let Err(error) = write_shared_state(profile_root, &state, true) {
        eprintln!("warning: failed to write shared Nous auth store: {error}");
    }
    Ok(updated)
}

/// Parse the optional Portal refresh-session horizon into an ISO timestamp (`nous_refresh_expires_at`).
pub(super) fn refresh_horizon_iso(
    tokens: &Map<String, Value>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    let reported = tokens.get("refresh_token_expires_in")?;
    let ttl = match reported {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !ttl.is_finite() || ttl <= 0.0 || ttl > MAX_REFRESH_HORIZON_SECONDS {
        return None;
    }
    Some(super::iso_after(now, ttl as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state(access: &str, refresh: &str) -> Value {
        json!({
            "access_token": access, "refresh_token": refresh, "token_type": "Bearer",
            "scope": "inference:invoke", "client_id": "hermes-cli",
            "portal_base_url": "https://portal.test",
            "inference_base_url": "https://inference.test/v1",
            "obtained_at": "2026-01-01T00:00:00Z", "expires_at": "2026-01-01T01:00:00Z",
            "grant_obtained_at": "2026-01-01T00:00:00Z", "agent_key": "secret-agent"
        })
    }

    #[test]
    fn shared_store_roundtrips_without_volatile_fields_and_is_private() {
        let root = tempfile::tempdir().unwrap();
        write_shared_state(root.path(), &state("at", "rt"), false).unwrap();
        let loaded = read_shared_state(root.path()).unwrap();
        assert_eq!(loaded["access_token"], "at");
        assert_eq!(loaded["refresh_token"], "rt");
        assert_eq!(loaded["portal_base_url"], "https://portal.test");
        assert!(loaded.get("agent_key").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(shared_store_path(root.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        clear_shared_state(root.path());
        assert!(read_shared_state(root.path()).is_none());
    }

    #[test]
    fn renewal_keeps_another_identity_and_newer_copy() {
        let root = tempfile::tempdir().unwrap();
        let mut first = state("at-1", "rt-1");
        first["access_token"] = json!("h.eyJzdWIiOiJhbGljZSIsImlhdCI6MTAwMH0.s");
        first["obtained_at"] = json!("2026-01-01T00:00:00Z");
        write_shared_state(root.path(), &first, false).unwrap();

        let newer = json!({
            "access_token": "h.eyJzdWIiOiJhbGljZSIsImlhdCI6MjAwMH0.s",
            "refresh_token": "rt-2", "obtained_at": "2026-01-02T00:00:00Z"
        });
        write_shared_state(root.path(), &newer, true).unwrap();
        assert_eq!(
            read_shared_state(root.path()).unwrap()["refresh_token"],
            "rt-2"
        );
        // An older renewal does not roll back the shared copy.
        write_shared_state(root.path(), &first, true).unwrap();
        assert_eq!(
            read_shared_state(root.path()).unwrap()["refresh_token"],
            "rt-2"
        );

        // Another account's renewal is preserved beside the primary identity.
        let other = json!({
            "access_token": "h.eyJzdWIiOiJib2IiLCJpYXQiOjMwMDB9.s",
            "refresh_token": "rt-other"
        });
        write_shared_state(root.path(), &other, true).unwrap();
        let held = read_shared_state(root.path()).unwrap();
        assert_eq!(held["refresh_token"], "rt-2");
        assert_eq!(held["renewal"]["refresh_token"], "rt-other");
    }

    #[test]
    fn grant_expiry_uses_horizon_then_thirty_day_fallback() {
        let now = chrono::Utc::now();
        let recent = json!({"grant_obtained_at": now.to_rfc3339()});
        assert!(!grant_expiring(&recent));
        assert!(grant_expires_at(&recent).is_some());

        let soon = json!({"grant_obtained_at": now.to_rfc3339(),
            "refresh_expires_at": (now + chrono::TimeDelta::hours(2)).to_rfc3339()});
        assert!(grant_expiring(&soon));
        assert!(grant_expires_at(&soon).unwrap().contains('T'));

        let old = json!({"grant_obtained_at": (now - chrono::TimeDelta::days(31)).to_rfc3339()});
        assert!(grant_expiring(&old));
    }

    #[test]
    fn credential_state_roundtrip_refreshes_pool_credential() {
        let root = tempfile::tempdir().unwrap();
        let credential = Credential {
            label: "nous-acct".to_owned(),
            access_token: "at".to_owned(),
            refresh_token: Some("rt".to_owned()),
            inference_base_url: Some("https://inference.test/v1".to_owned()),
            base_url: Some("https://inference.test/v1".to_owned()),
            expires_at: Some("2026-01-01T01:00:00Z".to_owned()),
            ..Credential::api_key("nous-acct".into(), "at".into(), None)
        };
        let state = provider_state_from_credential(&credential);
        store::save_provider_state(root.path(), PROVIDER, &state, ActiveMode::IfUnset).unwrap();
        let loaded = store::load_provider_state(root.path(), PROVIDER).unwrap();
        let rebuilt = credential_from_state(&loaded).unwrap();
        assert_eq!(rebuilt.refresh_token.as_deref(), Some("rt"));
        assert_eq!(rebuilt.source, DEVICE_CODE_SOURCE);
        assert_eq!(
            rebuilt.inference_base_url.as_deref(),
            Some("https://inference.test/v1")
        );
        assert!(is_guest_state(&json!({"auth_method": "anonymous"})));
        assert!(
            credential_from_state(&json!({"auth_method": "anonymous", "access_token": "x"}))
                .is_none()
        );
    }

    #[test]
    fn refresh_horizon_accepts_only_bounded_positive_values() {
        let now = chrono::Utc::now();
        let mut tokens = Map::new();
        tokens.insert("refresh_token_expires_in".into(), json!(3600));
        assert!(refresh_horizon_iso(&tokens, now).is_some());
        tokens.insert("refresh_token_expires_in".into(), json!(0));
        assert!(refresh_horizon_iso(&tokens, now).is_none());
        tokens.insert("refresh_token_expires_in".into(), json!(10_000_000_000u64));
        assert!(refresh_horizon_iso(&tokens, now).is_none());
        tokens.insert("refresh_token_expires_in".into(), json!("not-a-number"));
        assert!(refresh_horizon_iso(&tokens, now).is_none());
    }
}
