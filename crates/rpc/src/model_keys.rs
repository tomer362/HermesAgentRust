//! `model.save_key` and `model.disconnect`: save a provider API key into the profile's `.env` and
//! remove every credential (profile env vars and `auth.json` OAuth/pool state) for a provider.
//!
//! Mirrors the bounded credential-store behavior of upstream `tui_gateway/methods_complete.py`:
//! required-field and provider/auth validation, managed-install read-only refusal, `.env`
//! atomic writes/removals, auth-store clearing, and the refreshed provider inventory row.

use std::path::Path;

use hermes_config::env_file;
use hermes_providers::registry::ProviderProfile;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn lookup_profile(slug: &str) -> Option<&'static ProviderProfile> {
    let normalized = hermes_providers::catalog::normalize_provider(slug);
    hermes_providers::registry::profile(slug)
        .or_else(|| hermes_providers::registry::profile(&normalized))
        .or_else(|| hermes_providers::registry::route_profile(slug))
}

fn provider_name(slug: &str, profile: Option<&ProviderProfile>) -> String {
    profile
        .and_then(|profile| profile.display_name)
        .map(str::to_owned)
        .or_else(|| {
            hermes_providers::catalog::canonical_provider(slug).map(|entry| entry.label.to_owned())
        })
        .unwrap_or_else(|| {
            profile
                .map(|profile| profile.name.to_owned())
                .unwrap_or_else(|| slug.to_owned())
        })
}

fn env_vars(profile: Option<&ProviderProfile>) -> Vec<String> {
    let mut vars = Vec::new();
    if let Some(profile) = profile {
        if !profile.key_env.is_empty() {
            vars.push(profile.key_env.to_owned());
        }
        for name in hermes_providers::registry::credential_envs(profile) {
            if !vars.iter().any(|existing| existing == name) {
                vars.push((*name).to_owned());
            }
        }
    }
    vars
}

fn managed_refusal(profile_root: &Path) -> Option<RpcError> {
    hermes_config::managed::is_managed_install(profile_root)
        .then(|| RpcError::new(4006, "managed install — credentials are read-only"))
}

pub(crate) fn save_key(
    profile_root: &Path,
    params: &Map<String, Value>,
    current_provider: &str,
) -> Result<Value, RpcError> {
    let slug = param_string(params, "slug");
    let api_key = param_string(params, "api_key");
    if slug.is_empty() || api_key.is_empty() {
        return Err(RpcError::new(4001, "slug and api_key are required"));
    }
    if let Some(error) = managed_refusal(profile_root) {
        return Err(error);
    }
    let Some(profile) = lookup_profile(&slug) else {
        return Err(RpcError::new(4002, format!("unknown provider: {slug}")));
    };
    let name = provider_name(&slug, Some(profile));
    if profile.key_env.is_empty() && hermes_providers::registry::credential_envs(profile).is_empty()
    {
        if profile.name.contains("oauth") || slug.contains("oauth") {
            return Err(RpcError::new(
                4003,
                format!("{name} uses oauth auth — run `hermes model` to configure"),
            ));
        }
        return Err(RpcError::new(
            4004,
            format!("no env var defined for {name}"),
        ));
    }
    let env_var = if !profile.key_env.is_empty() {
        profile.key_env.to_owned()
    } else {
        hermes_providers::registry::credential_envs(profile)[0].to_owned()
    };
    env_file::set_env_value(profile_root, &env_var, &api_key)
        .map_err(|error| RpcError::new(5034, error.to_string()))?;
    let canonical = hermes_providers::catalog::normalize_provider(&slug);
    let entry = hermes_providers::catalog::canonical_provider(&canonical);
    let models = hermes_providers::catalog::static_catalog(&canonical);
    let model_list: Vec<Value> = models.iter().map(|model| json!(model)).collect();
    let current = current_provider.trim().to_ascii_lowercase();
    let is_current = !current.is_empty()
        && (current == slug.to_ascii_lowercase()
            || hermes_providers::catalog::normalize_provider(&current) == canonical);
    Ok(json!({
        "provider": {
            "slug": slug,
            "name": entry.map(|entry| entry.label).unwrap_or(&name),
            "description": entry.map(|entry| entry.description).unwrap_or_default(),
            "models": model_list,
            "total_models": models.len(),
            "is_current": is_current,
            "is_user_defined": false,
            "source": "builtin",
            "auth_type": "api_key",
            "authenticated": true,
            "key_env": env_var,
        }
    }))
}

pub(crate) fn disconnect(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let slug = param_string(params, "slug");
    if slug.is_empty() {
        return Err(RpcError::new(4001, "slug is required"));
    }
    let profile = lookup_profile(&slug);
    let name = provider_name(&slug, profile);
    let vars = env_vars(profile);
    for var in &vars {
        if hermes_config::managed::is_env_managed(var) {
            return Err(RpcError::new(
                5035,
                format!(
                    "Cannot remove {var}: it is managed by your administrator ({}) and cannot be changed.",
                    hermes_config::managed::managed_source(".env")
                ),
            ));
        }
    }
    let mut cleared_env = false;
    for var in &vars {
        match env_file::remove_env_value(profile_root, var) {
            Ok(removed) => cleared_env |= removed,
            Err(error) => return Err(RpcError::new(5035, error.to_string())),
        }
    }
    let cleared_auth = hermes_providers::pool::clear_provider_auth(profile_root, Some(&slug))
        .map_err(|error| RpcError::new(5035, error.to_string()))?
        .is_some_and(|(_, cleared)| cleared);
    if !cleared_env && !cleared_auth {
        return Err(RpcError::new(
            4005,
            format!("no credentials found for {slug}"),
        ));
    }
    Ok(json!({
        "slug": slug,
        "name": name,
        "disconnected": true,
    }))
}
