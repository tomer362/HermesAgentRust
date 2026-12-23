//! Effective fallback provider chain and per-entry route resolution
//! (`hermes_cli/fallback_config.py` + the resolution-time walk in `runtime_provider.py`).
//!
//! `fallback_providers` keeps its order; legacy `fallback_model` entries append unless they
//! describe the same normalized provider/model/base_url route. Each entry resolves to the same
//! [`crate::custom::Route`] the runtime switch builds, including OAuth pools, provider auth-store
//! tokens, env keys, inline keys and `key_env`.

use std::path::Path;

use hermes_config::credentials::ProfileEnv;
use hermes_config::model::ModelConfig;
use serde_json::{Value, json};

use crate::api_mode::ApiMode;
use crate::catalog;
use crate::custom::Route;
use crate::oauth::store;
use crate::pool;

/// Identity normalization for fallback deduplication: aliases collapse through the picker table,
/// `opencode`/`opencode-zen` are treated as one backend (upstream rename alias).
pub fn normalize_fallback_provider(provider: &str) -> String {
    let raw = provider.trim().to_ascii_lowercase();
    match raw.as_str() {
        "opencode" | "opencode-zen" => "opencode".to_owned(),
        _ => catalog::normalize_provider(&raw),
    }
}

fn normalized_base_url(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty())
}

/// One normalized fallback entry.
#[derive(Clone, Debug, PartialEq)]
pub struct FallbackEntry {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
    pub api_mode: Option<String>,
    pub api_key: Option<String>,
    pub key_env: Option<String>,
    /// Original object with normalized provider/model/base_url retained, for config rewrites.
    pub raw: Value,
}

impl FallbackEntry {
    fn from_value(item: &Value) -> Option<Self> {
        let object = item.as_object()?;
        let provider = object
            .get("provider")
            .and_then(Value::as_str)?
            .trim()
            .to_owned();
        let model = object
            .get("model")
            .and_then(Value::as_str)?
            .trim()
            .to_owned();
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let base_url = normalized_base_url(object.get("base_url"));
        let mut raw = item.clone();
        if let Some(map) = raw.as_object_mut() {
            map.insert("provider".into(), Value::String(provider.clone()));
            map.insert("model".into(), Value::String(model.clone()));
            match &base_url {
                Some(base) => {
                    map.insert("base_url".into(), Value::String(base.clone()));
                }
                None => {
                    map.remove("base_url");
                }
            }
        }
        Some(Self {
            provider,
            model,
            base_url,
            api_mode: object
                .get("api_mode")
                .or_else(|| object.get("transport"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
                .map(str::to_owned),
            api_key: object
                .get("api_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned),
            key_env: object
                .get("key_env")
                .or_else(|| object.get("api_key_env"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            raw,
        })
    }

    fn identity(&self) -> (String, String, String) {
        (
            normalize_fallback_provider(&self.provider),
            self.model.trim().to_lowercase(),
            self.base_url
                .as_deref()
                .unwrap_or("")
                .trim_end_matches('/')
                .to_lowercase(),
        )
    }

    /// The explicit inline key, else resolved `key_env` (mirrors `resolve_entry_api_key`).
    pub fn resolve_api_key(&self, env: &ProfileEnv) -> Option<String> {
        if let Some(key) = &self.api_key
            && !key.trim().is_empty()
        {
            return Some(key.clone());
        }
        self.key_env.as_deref().and_then(|name| {
            env.resolve(name, |name| std::env::var(name).ok())
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
    }
}

/// `get_fallback_chain`: merge `fallback_providers` then legacy `fallback_model`, deduplicating
/// by normalized route while preserving config order and extra keys.
pub fn get_fallback_chain(config: &Value) -> Vec<FallbackEntry> {
    let mut chain = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for key in ["fallback_providers", "fallback_model"] {
        let Some(raw) = config.get(key) else {
            continue;
        };
        let items: Vec<Value> = match raw {
            Value::Array(items) => items.clone(),
            Value::Object(_) => vec![raw.clone()],
            _ => Vec::new(),
        };
        for item in items {
            let Some(entry) = FallbackEntry::from_value(&item) else {
                continue;
            };
            if seen.insert(entry.identity()) {
                chain.push(entry);
            }
        }
    }
    chain
}

fn oauth_token_from_store(profile_root: &Path, provider: &str) -> Option<String> {
    let state = store::load_provider_state(profile_root, provider)?;
    let text = |value: &Value, keys: &[&str]| {
        keys.iter().find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
    };
    text(
        state.get("tokens").unwrap_or(&Value::Null),
        &["access_token"],
    )
    .or_else(|| text(&state, &["access_token", "agent_key"]))
    .or_else(|| {
        if provider != "qwen-oauth" {
            return None;
        }
        let path = crate::oauth::qwen::auth_path();
        let text = std::fs::read_to_string(path).ok()?;
        let value: Value = serde_json::from_str(&text).ok()?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    })
}

fn pool_or_state_token(profile_root: &Path, provider: &str) -> Option<String> {
    if let Ok(pool) = pool::Pool::load(
        profile_root,
        provider,
        pool::Strategy::for_profile(profile_root, provider),
    ) && let Some(entry) = pool.peek(pool::now())
    {
        let key = entry.runtime_key().trim();
        if !key.is_empty() {
            return Some(key.to_owned());
        }
    }
    oauth_token_from_store(profile_root, provider)
}

fn env_value(env: &ProfileEnv, name: &str) -> Option<String> {
    env.resolve(name, |name| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_mode(mode: Option<&str>) -> Option<ApiMode> {
    mode.and_then(|text| ApiMode::configured(Some(text)).ok())
}

/// Resolve one fallback entry into a usable route, mirroring the runtime switch's credential
/// resolution (entry key -> env -> pool/state -> custom provider config).
pub fn resolve_entry_route(
    profile_root: &Path,
    entry: &FallbackEntry,
    env: &ProfileEnv,
) -> Result<Route, String> {
    let normalized = catalog::normalize_provider(&entry.provider);
    let explicit_key = match entry.api_key.as_deref() {
        Some(key) if key.contains("${") => Some(
            hermes_config::secret_refs::resolve_text_for_profile(Some(profile_root), key)
                .map_err(|error| error.to_string())?
                .trim()
                .to_owned(),
        )
        .filter(|key| !key.is_empty()),
        _ => entry.resolve_api_key(env),
    };

    // Configured custom provider by name/key.
    if let Ok(text) = hermes_config::profile_config::read_config(profile_root)
        && let Ok(config) = ModelConfig::parse_for_profile(profile_root, &text)
        && let Some(custom) = crate::custom::find(&config.custom_providers, &entry.provider)
    {
        let mut route = crate::custom::route(
            custom,
            entry.base_url.as_deref(),
            explicit_key.clone(),
            parse_mode(entry.api_mode.as_deref()),
            entry.api_mode.as_deref(),
        );
        route.model = Some(entry.model.clone());
        if !route.key.trim().is_empty() || route.key_source.is_some() {
            return Ok(route);
        }
        if let Some(key) = pool_or_state_token(profile_root, &route.pool_key) {
            route.key = key;
            return Ok(route);
        }
        return Err(format!(
            "No usable credentials found for {}.",
            entry.provider
        ));
    }

    if normalized == "custom" {
        let Some(base_url) = entry.base_url.clone() else {
            return Err("custom fallback entry requires base_url.".to_owned());
        };
        let key = explicit_key
            .or_else(|| pool_or_state_token(profile_root, "custom"))
            .unwrap_or_else(|| "no-key-required".to_owned());
        let mode = parse_mode(entry.api_mode.as_deref())
            .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
        return Ok(Route {
            provider: "custom".to_owned(),
            base_url,
            model: Some(entry.model.clone()),
            mode,
            key,
            key_source: None,
            headers: Vec::new(),
            extra_body: None,
            tls: Default::default(),
            session_affinity_header: None,
            affinity_key: None,
            pool_key: "custom".to_owned(),
        });
    }

    // Built-in routing profile.
    if let Some(profile) = crate::registry::route_profile(&normalized) {
        let key = explicit_key
            .or_else(|| pool_or_state_token(profile_root, profile.name))
            .or_else(|| env_value(env, profile.key_env))
            .or_else(|| {
                crate::registry::credential_envs(profile)
                    .iter()
                    .find_map(|name| env_value(env, name))
            });
        let key = match key {
            Some(key) => key,
            None if !crate::registry::requires_credential(profile) => {
                crate::custom::LMSTUDIO_NOAUTH_PLACEHOLDER.to_owned()
            }
            None => return Err(format!("No usable credentials found for {}.", profile.name)),
        };
        let mut base_url = entry.base_url.clone();
        if base_url.is_none()
            && let Some(name) = profile.route_base_url_env
        {
            base_url = env_value(env, name);
        }
        if base_url.is_none()
            && let Some(name) = profile.aux_base_url_env
        {
            base_url = env_value(env, name);
        }
        base_url = base_url.map(|url| url.trim_end_matches('/').to_owned());
        let mut base_url = base_url.unwrap_or_else(|| profile.base_url.to_owned());
        if profile.name == "lmstudio" {
            base_url = crate::registry::normalize_lmstudio_base_url(&base_url);
        }
        let mode = parse_mode(entry.api_mode.as_deref())
            .or_else(|| crate::registry::declared_api_mode(profile))
            .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
        return Ok(Route {
            provider: profile.name.to_owned(),
            base_url,
            model: Some(entry.model.clone()),
            mode,
            key,
            key_source: None,
            headers: Vec::new(),
            extra_body: None,
            tls: Default::default(),
            session_affinity_header: None,
            affinity_key: None,
            pool_key: profile.name.to_owned(),
        });
    }

    // OAuth registry providers without a routing profile.
    let oauth: Option<(&str, Option<&str>, Option<ApiMode>)> = match normalized.as_str() {
        "openai-codex" => Some((
            "https://chatgpt.com/backend-api/codex",
            Some("HERMES_CODEX_BASE_URL"),
            Some(ApiMode::CodexResponses),
        )),
        "xai-oauth" => Some((
            crate::oauth::xai::DEFAULT_BASE_URL,
            Some("HERMES_XAI_BASE_URL"),
            Some(ApiMode::CodexResponses),
        )),
        "minimax-oauth" => Some((
            crate::oauth::minimax::GLOBAL_INFERENCE,
            Some("HERMES_MINIMAX_BASE_URL"),
            Some(ApiMode::AnthropicMessages),
        )),
        "qwen-oauth" => Some((
            crate::oauth::qwen::DEFAULT_BASE_URL,
            Some("HERMES_QWEN_BASE_URL"),
            None,
        )),
        _ => None,
    };
    if let Some((default_base, base_env, default_mode)) = oauth {
        let key = explicit_key
            .or_else(|| pool_or_state_token(profile_root, &normalized))
            .or_else(|| {
                // OAuth providers also accept their API-key fallback variable.
                match normalized.as_str() {
                    "xai-oauth" => env_value(env, "XAI_API_KEY"),
                    "qwen-oauth" => env_value(env, "QWEN_API_KEY"),
                    "minimax-oauth" => env_value(env, "MINIMAX_API_KEY"),
                    "openai-codex" => env_value(env, "OPENAI_API_KEY"),
                    _ => None,
                }
            });
        let Some(key) = key else {
            return Err(format!("No usable credentials found for {normalized}."));
        };
        let base_url = entry
            .base_url
            .clone()
            .or_else(|| base_env.and_then(|name| env_value(env, name)))
            .unwrap_or_else(|| default_base.to_owned())
            .trim_end_matches('/')
            .to_owned();
        let mode = parse_mode(entry.api_mode.as_deref())
            .or(default_mode)
            .unwrap_or_else(|| ApiMode::infer_from_url(&base_url));
        return Ok(Route {
            provider: normalized.clone(),
            base_url,
            model: Some(entry.model.clone()),
            mode,
            key,
            key_source: None,
            headers: Vec::new(),
            extra_body: None,
            tls: Default::default(),
            session_affinity_header: None,
            affinity_key: None,
            pool_key: normalized,
        });
    }

    if crate::registry::is_known_auth_provider(&normalized) {
        return Err(format!("No usable credentials found for {normalized}."));
    }
    Err(format!(
        "Unknown provider '{}'. Check 'hermes model' for available providers, or run 'hermes doctor' to diagnose config issues.",
        entry.provider.to_lowercase()
    ))
}

/// The first fallback entry whose route resolves, along with its resolved route.
pub fn first_usable_fallback(
    profile_root: &Path,
    config: &Value,
) -> Option<(FallbackEntry, Route)> {
    let env = ProfileEnv::load(profile_root);
    for entry in get_fallback_chain(config) {
        if let Ok(route) = resolve_entry_route(profile_root, &entry, &env) {
            return Some((entry, route));
        }
    }
    None
}

/// Serialize a chain back to the `fallback_providers` shape.
pub fn chain_values(chain: &[FallbackEntry]) -> Vec<Value> {
    chain.iter().map(|entry| entry.raw.clone()).collect()
}

/// The one-line entry formatter used by CLI checks/docs (`_format_entry`).
pub fn describe_entry(entry: &FallbackEntry) -> String {
    let mut text = format!("{}  (via {})", entry.model, entry.provider);
    if let Some(base) = &entry.base_url {
        text.push_str(&format!("  [{base}]"));
    }
    text
}

/// JSON summary for a resolved chain (used by tests / diagnostics).
pub fn chain_json(config: &Value) -> Value {
    json!({
        "entries": get_fallback_chain(config)
            .iter()
            .map(|entry| entry.raw.clone())
            .collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests;
