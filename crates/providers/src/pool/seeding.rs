//! Credential-pool seeding on load, mirroring upstream `agent/credential_pool.py::load_pool`:
//! API-key provider environment variables (including numbered `VAR_2`, `VAR_3`, ... siblings),
//! persisted OAuth singletons (`providers.<id>`), borrowed Claude Code / Hermes PKCE logins,
//! Qwen CLI credentials, and configured custom-provider keys.
//!
//! Seeding is non-destructive for environment-backed rows (a process without an exported key
//! never deletes another process's row), honors `suppressed_sources` written by
//! `hermes auth remove`, refreshes an existing source in place (a rotated token clears stale
//! exhaustion and per-model cooldowns), and prunes borrowed file singletons whose backing file
//! disappeared.

use std::collections::BTreeSet;
use std::path::Path;

use hermes_config::model::ModelConfig;
use serde_json::{Map, Value};

use super::{Credential, label_from_token, normalize_priorities};
use crate::oauth::{anthropic, codex, minimax, nous, xai};
use crate::registry;

const OAUTH_PROVIDERS: [&str; 5] = [
    "nous",
    "openai-codex",
    "xai-oauth",
    "minimax-oauth",
    "qwen-oauth",
];
const MAX_ENV_SIBLINGS: u32 = 32;

struct Seeder {
    suppressed: Vec<String>,
    changed: bool,
    active_sources: BTreeSet<String>,
}

impl Seeder {
    fn new(suppressed: Vec<String>) -> Self {
        Self {
            suppressed,
            changed: false,
            active_sources: BTreeSet::new(),
        }
    }

    fn is_suppressed(&self, source: &str) -> bool {
        self.suppressed.iter().any(|value| value == source)
    }

    fn upsert(
        &mut self,
        entries: &mut Vec<Credential>,
        source: &str,
        incoming: Credential,
    ) -> bool {
        if self.is_suppressed(source) {
            return false;
        }
        self.active_sources.insert(source.to_owned());
        let changed = upsert_entry(entries, source, incoming);
        self.changed |= changed;
        changed
    }

    fn remove_sources(&mut self, entries: &mut Vec<Credential>, sources: &[&str]) -> bool {
        let before = entries.len();
        entries.retain(|entry| !sources.contains(&entry.source.as_str()));
        let pruned = entries.len() != before;
        self.changed |= pruned;
        pruned
    }
}

fn suppressed_for(document: &Map<String, Value>, provider: &str) -> Vec<String> {
    document
        .get("suppressed_sources")
        .and_then(|section| section.get(provider))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn model_config(profile_root: &Path) -> Option<ModelConfig> {
    let raw = hermes_config::profile_config::read_config(profile_root).ok()?;
    ModelConfig::parse_for_profile(profile_root, &raw).ok()
}

fn raw_config_document(profile_root: &Path) -> Option<Value> {
    let raw = hermes_config::profile_config::read_config(profile_root).ok()?;
    hermes_config::document::parse_document(&raw).ok()
}

fn adopt_external_logins(config: Option<&Value>) -> bool {
    config
        .and_then(|config| {
            hermes_config::document::get_path(config, "auth.adopt_external_logins")
                .ok()
                .flatten()
        })
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn provider_state<'a>(document: &'a Map<String, Value>, provider: &str) -> Option<&'a Value> {
    document
        .get("providers")
        .and_then(|providers| providers.get(provider))
        .filter(|state| state.is_object())
}

fn state_label(state: &Value) -> Option<String> {
    state
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
}

fn existing_provider_entries(entries: &[Credential], provider: &str) -> bool {
    entries.iter().any(|entry| {
        entry.extra.get("provider").and_then(Value::as_str) == Some(provider)
            || matches!(
                (provider, entry.source.as_str()),
                (
                    "anthropic",
                    "claude_code" | "hermes_pkce" | "manual:hermes_pkce"
                ) | ("nous", "device_code" | "manual:device_code")
                    | ("openai-codex", "device_code" | "manual:device_code")
                    | ("xai-oauth", "device_code" | "manual:device_code")
                    | ("minimax-oauth", "manual:minimax_oauth" | "oauth")
                    | ("qwen-oauth", "qwen-cli" | "manual:qwen_cli")
            )
    })
}

fn provider_explicitly_configured(
    provider: &str,
    config: Option<&ModelConfig>,
    document: &Map<String, Value>,
    entries: &[Credential],
) -> bool {
    if document.get("active_provider").and_then(Value::as_str) == Some(provider) {
        return true;
    }
    if let Some(configured) = config.and_then(|config| config.provider.as_deref()) {
        let normalized = hermes_config::providers::normalize_name(configured);
        if normalized == provider
            || registry::route_profile(&normalized).is_some_and(|profile| profile.name == provider)
        {
            return true;
        }
    }
    existing_provider_entries(entries, provider)
}

fn env_value(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn base_url_env(
    profile: Option<&registry::ProviderProfile>,
    data: Option<&crate::provider_data::ProviderData>,
) -> Option<String> {
    if let Some(profile) = profile
        && let Some(variable) = profile.route_base_url_env.or(profile.aux_base_url_env)
    {
        return Some(variable.to_owned());
    }
    data.and_then(|data| {
        data.env_vars
            .iter()
            .copied()
            .find(|name| name.contains("BASE_URL") || name.ends_with("_URL"))
            .map(str::to_owned)
    })
}

fn env_key_vars(
    provider: &str,
    profile: Option<&registry::ProviderProfile>,
    data: Option<&crate::provider_data::ProviderData>,
    entries: &[Credential],
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if provider == "openrouter" {
        names.push("OPENROUTER_API_KEY".to_owned());
    } else if provider == "anthropic" {
        for name in [
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ] {
            names.push(name.to_owned());
        }
    } else {
        if let Some(profile) = profile {
            names.push(profile.key_env.to_owned());
            for name in registry::credential_envs(profile) {
                names.push((*name).to_owned());
            }
        }
        if let Some(data) = data {
            for name in data.env_vars {
                if !name.contains("BASE_URL") && !name.ends_with("_URL") && !name.contains("URL") {
                    names.push((*name).to_owned());
                }
            }
        }
    }
    let mut with_siblings = Vec::new();
    for base in &names {
        if !with_siblings.contains(base) {
            with_siblings.push(base.clone());
        }
        let mut number = 2;
        while number <= MAX_ENV_SIBLINGS {
            let candidate = format!("{base}_{number}");
            if env_value(env, &candidate).is_none() {
                break;
            }
            if !with_siblings.contains(&candidate) {
                with_siblings.push(candidate);
            }
            number += 1;
        }
    }
    for entry in entries {
        if let Some(name) = entry.source.strip_prefix("env:") {
            let name = name.trim();
            if !name.is_empty() && !with_siblings.iter().any(|existing| existing == name) {
                with_siblings.push(name.to_owned());
            }
        }
    }
    with_siblings
}

fn seedable_env_provider(
    provider: &str,
    data: Option<&crate::provider_data::ProviderData>,
    profile: Option<&registry::ProviderProfile>,
) -> bool {
    if OAUTH_PROVIDERS.contains(&provider)
        || provider == "bedrock"
        || provider == "vertex"
        || provider == "custom"
    {
        return false;
    }
    if let Some(data) = data {
        return data.auth_type == "api_key";
    }
    profile.is_some()
}

fn seed_env(
    provider: &str,
    entries: &mut Vec<Credential>,
    seeder: &mut Seeder,
    env: &dyn Fn(&str) -> Option<String>,
) {
    let normalized = hermes_config::providers::normalize_name(provider);
    let profile = registry::route_profile(&normalized).or_else(|| registry::profile(&normalized));
    let data = crate::provider_data::provider_data(provider)
        .or_else(|| crate::provider_data::resolve_provider_data(provider));
    if !seedable_env_provider(provider, data, profile) {
        return;
    }
    let default_base = profile
        .map(|profile| profile.base_url.to_owned())
        .filter(|url| !url.is_empty())
        .or_else(|| data.map(|data| data.base_url.to_owned()))
        .unwrap_or_default();
    if default_base.is_empty() {
        return;
    }
    let base_env = base_url_env(profile, data);
    let env_url = base_env
        .as_deref()
        .and_then(|variable| env_value(env, variable))
        .unwrap_or_default();
    let profile_name = profile.map(|profile| profile.name);
    let names = env_key_vars(provider, profile, data, entries, env);
    for variable in names {
        let Some(token) = env_value(env, &variable) else {
            continue;
        };
        let base_url = crate::route_settings::runtime_base_url(
            profile_name.or(Some(provider)),
            &token,
            &default_base,
            &env_url,
        );
        let mut payload = Credential::api_key(variable.clone(), token, Some(base_url));
        payload.source = format!("env:{variable}");
        seeder.upsert(entries, &format!("env:{variable}"), payload);
    }
}

fn seed_singletons(
    profile_root: &Path,
    provider: &str,
    document: &Map<String, Value>,
    entries: &mut Vec<Credential>,
    seeder: &mut Seeder,
    env: &dyn Fn(&str) -> Option<String>,
    config: Option<&ModelConfig>,
    raw_config: Option<&Value>,
) {
    match provider {
        "nous" => {
            if let Some(state) = provider_state(document, "nous") {
                if nous::is_guest_state(state) {
                    seeder.remove_sources(entries, &["device_code", "manual:device_code"]);
                    return;
                }
                let Some(mut credential) = nous::credential_from_state(state) else {
                    return;
                };
                credential.source = nous::DEVICE_CODE_SOURCE.to_owned();
                credential.label = state_label(state)
                    .unwrap_or_else(|| label_from_token(credential.runtime_key(), "device_code"));
                let source = credential.source.clone();
                seeder.upsert(entries, &source, credential);
            }
        }
        "openai-codex" => {
            if let Some(state) = provider_state(document, "openai-codex")
                && let Some(mut credential) = codex::credential_from_state(state)
            {
                let source = credential.source.clone();
                if seeder.is_suppressed("device_code") || seeder.is_suppressed(&source) {
                    return;
                }
                credential.label = state_label(state)
                    .unwrap_or_else(|| label_from_token(&credential.access_token, "device_code"));
                seeder.upsert(entries, &source, credential);
            }
        }
        "xai-oauth" => {
            if let Some(state) = provider_state(document, "xai-oauth")
                && let Some(mut credential) = xai::credential_from_state(state)
            {
                let source = credential.source.clone();
                if seeder.is_suppressed("device_code")
                    || seeder.is_suppressed("manual:device_code")
                    || seeder.is_suppressed(&source)
                {
                    return;
                }
                let custom = state_label(state);
                credential.label = custom
                    .unwrap_or_else(|| label_from_token(&credential.access_token, "device_code"));
                seeder.upsert(entries, &source, credential);
            }
        }
        "minimax-oauth" => {
            if let Some(state) = provider_state(document, "minimax-oauth")
                && let Some(mut credential) = minimax::credential_from_state(state)
            {
                let source = credential.source.clone();
                if seeder.is_suppressed("oauth") || seeder.is_suppressed(&source) {
                    return;
                }
                credential.label = state_label(state)
                    .unwrap_or_else(|| label_from_token(&credential.access_token, "oauth"));
                seeder.upsert(entries, &source, credential);
            }
        }
        "anthropic" => seed_anthropic_singletons(
            profile_root,
            document,
            entries,
            seeder,
            env,
            config,
            raw_config,
        ),
        _ => {}
    }
}

fn read_hermes_pkce_file(profile_root: &Path) -> Option<(String, Option<String>, Option<String>)> {
    let text = std::fs::read_to_string(profile_root.join(".anthropic_oauth.json")).ok()?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let access = value
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?
        .to_owned();
    let refresh = value
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_owned);
    let expires_at_ms = value
        .get("expiresAt")
        .and_then(Value::as_i64)
        .map(|millis| millis.to_string());
    Some((access, refresh, expires_at_ms))
}

fn claude_code_file_path(
    profile_root: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<std::path::PathBuf> {
    if let Some(dir) = env_value(env, "CLAUDE_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir).join(".credentials.json"));
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let path = std::path::PathBuf::from(home)
            .join(".claude")
            .join(".credentials.json");
        if path.exists() {
            return Some(path);
        }
    }
    let _ = profile_root;
    None
}

fn seed_anthropic_singletons(
    profile_root: &Path,
    document: &Map<String, Value>,
    entries: &mut Vec<Credential>,
    seeder: &mut Seeder,
    env: &dyn Fn(&str) -> Option<String>,
    config: Option<&ModelConfig>,
    raw_config: Option<&Value>,
) {
    let configured = provider_explicitly_configured("anthropic", config, document, entries)
        || env_value(env, "ANTHROPIC_API_KEY").is_some()
        || env_value(env, "ANTHROPIC_TOKEN").is_some()
        || env_value(env, "CLAUDE_CODE_OAUTH_TOKEN").is_some();
    if !configured {
        return;
    }
    let oauth_env =
        env_value(env, "ANTHROPIC_TOKEN").or_else(|| env_value(env, "CLAUDE_CODE_OAUTH_TOKEN"));
    if env_value(env, "ANTHROPIC_API_KEY").is_some() && oauth_env.is_none() {
        seeder.remove_sources(entries, &["hermes_pkce", "claude_code"]);
        return;
    }
    if let Some((access, refresh, expires_at_ms)) = read_hermes_pkce_file(profile_root) {
        let mut payload = Credential::api_key(
            label_from_token(&access, "hermes_pkce"),
            access,
            Some(anthropic::API_BASE_URL.to_owned()),
        );
        payload.auth_type = super::AUTH_TYPE_OAUTH.to_owned();
        payload.source = "hermes_pkce".to_owned();
        payload.refresh_token = refresh;
        if let Some(millis) = expires_at_ms
            .as_deref()
            .and_then(|value| value.parse::<i64>().ok())
        {
            payload.expires_at =
                chrono::DateTime::from_timestamp_millis(millis).map(|at| at.to_rfc3339());
            payload
                .extra
                .insert("expires_at_ms".to_owned(), Value::from(millis));
        }
        seeder.upsert(entries, "hermes_pkce", payload);
    }
    if !adopt_external_logins(raw_config) {
        seeder.remove_sources(entries, &["claude_code"]);
        return;
    }
    let claude = claude_code_file_path(profile_root, env)
        .and_then(|path| anthropic::read_credentials_file(&path))
        .or_else(|| anthropic::read_claude_code_credentials());
    if let Some(creds) = claude {
        let mut payload = Credential::api_key(
            label_from_token(&creds.access_token, "claude_code"),
            creds.access_token.clone(),
            Some(anthropic::API_BASE_URL.to_owned()),
        );
        payload.auth_type = super::AUTH_TYPE_OAUTH.to_owned();
        payload.source = "claude_code".to_owned();
        payload.refresh_token = creds.refresh_token.clone();
        if creds.expires_at_ms > 0 {
            payload.expires_at = chrono::DateTime::from_timestamp_millis(creds.expires_at_ms)
                .map(|at| at.to_rfc3339());
            payload
                .extra
                .insert("expires_at_ms".to_owned(), Value::from(creds.expires_at_ms));
        }
        seeder.upsert(entries, "claude_code", payload);
    }
}

fn prune_stale_seeded(
    entries: &mut Vec<Credential>,
    active_sources: &BTreeSet<String>,
    seeder: &mut Seeder,
) {
    let before = entries.len();
    entries.retain(|entry| {
        if is_manual_source(&entry.source) {
            return true;
        }
        if entry.source.starts_with("env:") {
            // Env rows are persistent references: a process without the variable never deletes
            // another process's row.
            return true;
        }
        if active_sources.contains(&entry.source) {
            return true;
        }
        !matches!(
            entry.source.as_str(),
            "claude_code" | "hermes_pkce" | "qwen-cli" | "qwen_cli"
        )
    });
    if entries.len() != before {
        seeder.changed = true;
    }
}

fn is_manual_source(source: &str) -> bool {
    let normalized = source.trim().to_ascii_lowercase();
    normalized == super::SOURCE_MANUAL || normalized.starts_with("manual:")
}

fn merge_seeded(existing: &mut Credential, incoming: Credential) -> bool {
    let mut changed = false;
    let incoming_key = incoming.runtime_key().trim().to_owned();
    let existing_key = existing.runtime_key().trim().to_owned();
    let token_changed = (!incoming_key.is_empty() && incoming_key != existing_key)
        || (!incoming.access_token.trim().is_empty()
            && incoming.access_token != existing.access_token);
    if !incoming.auth_type.trim().is_empty() && incoming.auth_type != existing.auth_type {
        existing.auth_type = incoming.auth_type;
        changed = true;
    }
    if !incoming.label.trim().is_empty() && existing.label.trim().is_empty() {
        existing.label = incoming.label;
        changed = true;
    }
    if !incoming.access_token.trim().is_empty() && incoming.access_token != existing.access_token {
        existing.access_token = incoming.access_token;
        changed = true;
    }
    // A singleton only refreshes the stored refresh token when its access token rotated (or the
    // row had none yet); a local pool edit with the same access token stays authoritative.
    let refresh_incoming = incoming
        .refresh_token
        .filter(|value| !value.trim().is_empty());
    if let Some(refresh) = refresh_incoming
        && existing.refresh_token.as_deref() != Some(refresh.as_str())
        && (token_changed
            || existing
                .refresh_token
                .as_deref()
                .is_none_or(|token| token.trim().is_empty()))
    {
        existing.refresh_token = Some(refresh);
        changed = true;
    }
    let env_source = existing.source.starts_with("env:");
    if let Some(base_url) = incoming.base_url.filter(|value| !value.trim().is_empty())
        && existing.base_url.as_deref() != Some(base_url.as_str())
        && (env_source
            || token_changed
            || existing
                .base_url
                .as_deref()
                .is_none_or(|url| url.trim().is_empty()))
    {
        existing.base_url = Some(base_url);
        changed = true;
    }
    if let Some(inference) = incoming
        .inference_base_url
        .filter(|value| !value.trim().is_empty())
        && existing.inference_base_url.as_deref() != Some(inference.as_str())
        && (env_source
            || token_changed
            || existing
                .inference_base_url
                .as_deref()
                .is_none_or(|url| url.trim().is_empty()))
    {
        existing.inference_base_url = Some(inference);
        changed = true;
    }
    if let Some(expires_at) = incoming.expires_at.filter(|value| !value.trim().is_empty())
        && existing.expires_at.as_deref() != Some(expires_at.as_str())
    {
        existing.expires_at = Some(expires_at);
        changed = true;
    }
    if let Some(last_refresh) = incoming
        .last_refresh
        .filter(|value| !value.trim().is_empty())
        && existing.last_refresh.as_deref() != Some(last_refresh.as_str())
    {
        existing.last_refresh = Some(last_refresh);
        changed = true;
    }
    if let Some(agent_key) = incoming.agent_key.filter(|value| !value.trim().is_empty())
        && existing.agent_key.as_deref() != Some(agent_key.as_str())
    {
        existing.agent_key = Some(agent_key);
        changed = true;
    }
    for (key, value) in incoming.extra {
        if existing.extra.get(&key) != Some(&value) {
            existing.extra.insert(key, value);
            changed = true;
        }
    }
    if token_changed {
        existing.last_status = None;
        existing.last_status_at = None;
        existing.last_error_code = None;
        existing.last_error_reason = None;
        existing.last_error_message = None;
        existing.last_error_reset_at = None;
        existing.extra.remove("failure_reason");
        existing.extra.remove("model_cooldowns");
        existing.extra.remove("model_cooldown_kinds");
        existing.extra.remove("secret_fingerprint");
        changed = true;
    }
    changed
}

fn upsert_entry(entries: &mut Vec<Credential>, source: &str, mut incoming: Credential) -> bool {
    incoming.source = source.to_owned();
    if incoming.label.trim().is_empty() {
        incoming.label = source.to_owned();
    }
    let matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.source == source)
        .map(|(index, _)| index)
        .collect();
    if let Some(&first) = matches.first() {
        let mut changed = false;
        if matches.len() > 1 {
            let mut kept = true;
            entries.retain(|entry| {
                if entry.source == source {
                    if kept {
                        kept = false;
                        return true;
                    }
                    return false;
                }
                true
            });
            changed = true;
        }
        if let Some(existing) = entries.iter_mut().find(|entry| entry.source == source) {
            changed |= merge_seeded(existing, incoming);
        }
        let _ = first;
        return changed;
    }
    let incoming_identity = incoming.runtime_key().trim().to_owned();
    if !incoming_identity.is_empty()
        && entries
            .iter()
            .any(|entry| entry.runtime_key().trim() == incoming_identity)
    {
        return false;
    }
    incoming.priority = entries
        .iter()
        .map(|entry| entry.priority)
        .max()
        .map_or(0, |max| max + 1);
    entries.push(incoming);
    true
}

/// Seed `provider`'s entries from the profile document, environment and config. Returns whether
/// the pool changed and should be persisted. `env` resolves a credential variable (normally
/// `hermes_config::credentials::secret`).
pub(crate) fn seed_pool(
    profile_root: &Path,
    provider: &str,
    entries: &mut Vec<Credential>,
    document: &Map<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let suppressed = suppressed_for(document, provider);
    let mut seeder = Seeder::new(suppressed);
    let config = model_config(profile_root);
    let raw_config = raw_config_document(profile_root);
    seed_singletons(
        profile_root,
        provider,
        document,
        entries,
        &mut seeder,
        env,
        config.as_ref(),
        raw_config.as_ref(),
    );
    seed_env(provider, entries, &mut seeder, env);
    let active_sources = seeder.active_sources.clone();
    prune_stale_seeded(entries, &active_sources, &mut seeder);
    seeder.changed |= normalize_priorities(provider, entries);
    entries.sort_by_key(|entry| entry.priority);
    seeder.changed
}
