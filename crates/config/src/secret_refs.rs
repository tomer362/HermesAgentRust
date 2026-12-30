//! Config writers keep credentials in `.env` and put only a `${VAR}` reference in `config.yaml`
//! (upstream `hermes_cli/config_secret_refs.py`).
//!
//! Derived variable names carry a hash of the exact endpoint or provider name so punctuation
//! variants (`my-host.com` / `my.host.com`, `a.com:8443` / `a.com/8443`) never share a key.

use sha2::{Digest, Sha256};

use serde_json::{Map, Value};

fn digest(text: &str) -> String {
    let hex: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    hex[..8].to_ascii_uppercase()
}

fn env_slug(text: &str) -> String {
    let mut out = String::new();
    let mut previous_underscore = false;
    for ch in text.to_ascii_uppercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            previous_underscore = false;
        } else if !previous_underscore {
            out.push('_');
            previous_underscore = true;
        }
    }
    out.trim_matches('_').to_owned()
}

pub fn model_api_key_env() -> String {
    "HERMES_MODEL_API_KEY".to_owned()
}

pub fn aux_api_key_env(task: &str) -> String {
    if task == "delegation" {
        return "HERMES_DELEGATION_API_KEY".to_owned();
    }
    let plain = !task.is_empty()
        && task
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_');
    let mut slug: String = task
        .to_ascii_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if !plain {
        slug = format!("{slug}_{}", digest(task));
    }
    format!("AUXILIARY_{slug}_API_KEY")
}

fn parse_url(url: &str) -> (String, String, Option<u16>, String) {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed
        .split_once("://")
        .map(|(scheme, rest)| (scheme.to_ascii_lowercase(), rest))
        .unwrap_or_else(|| (String::new(), trimmed));
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let (host, port) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(end) => {
                let host = authority[..=end].to_ascii_lowercase();
                let port = authority[end + 1..]
                    .strip_prefix(':')
                    .and_then(|port| port.parse::<u16>().ok());
                (host, port)
            }
            None => (authority.to_ascii_lowercase(), None),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port))
                if port.chars().all(|ch| ch.is_ascii_digit()) && !port.is_empty() =>
            {
                (host.to_ascii_lowercase(), port.parse::<u16>().ok())
            }
            _ => (authority.to_ascii_lowercase(), None),
        }
    };
    (scheme, host, port, path.to_owned())
}

fn canonical_endpoint(base_url: &str) -> String {
    let (scheme, host, port, path) = parse_url(base_url);
    let port = port.unwrap_or(match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => 0,
    });
    let path = path.trim_end_matches('/');
    format!("{scheme}://{host}:{port}{path}")
}

pub fn endpoint_identity(base_url: &str) -> String {
    let (_, host, port, path) = parse_url(base_url);
    if host.is_empty() {
        return String::new();
    }
    let mut identity = host;
    if let Some(port) = port {
        identity = format!("{identity}_{port}");
    }
    let path = path.trim_matches('/');
    if !path.is_empty() && !path.eq_ignore_ascii_case("v1") {
        identity = format!("{identity}_{path}");
    }
    format!("{identity}_{}", digest(&canonical_endpoint(base_url)))
}

pub fn custom_endpoint_key_env(identity: &str) -> String {
    let slug = env_slug(identity);
    if slug.is_empty() {
        "HERMES_CUSTOM_API_KEY".to_owned()
    } else {
        format!("HERMES_CUSTOM_{slug}_API_KEY")
    }
}

pub fn endpoint_api_key_env(base_url: &str) -> String {
    let identity = endpoint_identity(base_url);
    if identity.is_empty() {
        model_api_key_env()
    } else {
        custom_endpoint_key_env(&identity)
    }
}

pub fn provider_name_key_env(name: &str) -> String {
    let slug = env_slug(name);
    let slug = if slug.is_empty() {
        "CUSTOM".to_owned()
    } else {
        slug
    };
    format!("HERMES_PROVIDER_{slug}_{}_API_KEY", digest(name))
}

pub fn is_env_reference(value: &Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let trimmed = text.trim();
    let Some(inner) = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    !inner.is_empty() && !inner.contains('}')
}

fn greedy_literal(object: &Map<String, Value>, parts: &[String]) -> Option<(String, usize)> {
    for consumed in (1..=parts.len()).rev() {
        let candidate = parts[..consumed].join(".");
        if object.contains_key(&candidate) {
            return Some((candidate, consumed));
        }
    }
    None
}

/// `parts` regrouped the way `_set_nested` walks them (existing literal dotted keys are one
/// segment, so `providers.lab.example.api_key` classifies as the provider block it writes).
pub fn literal_path(parts: &[String], raw: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    let mut node: Option<&Value> = Some(raw);
    while index < parts.len() {
        let remaining = &parts[index..];
        if let Some(object) = node.and_then(Value::as_object)
            && let Some((literal, consumed)) = greedy_literal(object, remaining)
        {
            node = object.get(&literal);
            out.push(literal);
            index += consumed;
            continue;
        }
        let part = &parts[index];
        out.push(part.clone());
        node = match node {
            Some(Value::Array(items)) => part.parse::<usize>().ok().and_then(|pos| items.get(pos)),
            Some(Value::Object(map)) => map.get(part),
            _ => None,
        };
        index += 1;
    }
    out
}

fn config_block<'a>(parts: &[String], raw: &'a Value) -> Option<&'a Map<String, Value>> {
    let mut node = raw;
    for part in &parts[..parts.len().saturating_sub(1)] {
        node = match node {
            Value::Array(items) => part.parse::<usize>().ok().and_then(|pos| items.get(pos))?,
            Value::Object(map) => map.get(part)?,
            _ => return None,
        };
    }
    node.as_object()
}

fn block_base_url(block: Option<&Map<String, Value>>) -> String {
    let Some(block) = block else {
        return String::new();
    };
    ["base_url", "url", "api"]
        .iter()
        .find_map(|key| block.get(*key).and_then(Value::as_str))
        .map(|url| url.trim().to_owned())
        .unwrap_or_default()
}

fn custom_provider_entry_key_env(block: Option<&Map<String, Value>>, index: &str) -> String {
    let base_url = block_base_url(block);
    if !endpoint_identity(&base_url).is_empty() {
        return endpoint_api_key_env(&base_url);
    }
    let name = block
        .and_then(|block| block.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("custom_providers_{index}"));
    provider_name_key_env(&name)
}

/// The `.env` name for a credential config path `config set` stores by reference, or `None` for
/// paths it writes as given.
pub fn config_path_api_key_env(parts: &[String], raw: &Value) -> Option<String> {
    if parts.last().map(String::as_str) != Some("api_key") {
        return None;
    }
    let parts = literal_path(parts, raw);
    let head = &parts[..parts.len() - 1];
    match head {
        [model] if model == "model" => Some(model_api_key_env()),
        [delegation] if delegation == "delegation" => Some(aux_api_key_env("delegation")),
        [section, task] if section == "auxiliary" => Some(aux_api_key_env(task)),
        [section, name] if section == "providers" => Some(provider_name_key_env(name)),
        [section, index] if section == "custom_providers" => Some(custom_provider_entry_key_env(
            config_block(&parts, raw),
            index,
        )),
        _ => None,
    }
}

fn credential_blocks(config: &Value) -> Vec<&Map<String, Value>> {
    let mut blocks = Vec::new();
    if let Some(root) = config.as_object() {
        for key in ["model", "delegation"] {
            if let Some(block) = root.get(key).and_then(Value::as_object) {
                blocks.push(block);
            }
        }
        for section in ["auxiliary", "providers"] {
            if let Some(map) = root.get(section).and_then(Value::as_object) {
                blocks.extend(map.values().filter_map(Value::as_object));
            }
        }
        for section in ["custom_providers", "fallback_providers", "fallback_model"] {
            match root.get(section) {
                Some(Value::Array(rows)) => {
                    blocks.extend(rows.iter().filter_map(Value::as_object));
                }
                Some(Value::Object(row)) => blocks.push(row),
                _ => {}
            }
        }
    }
    blocks
}

/// True when a raw config block for another endpoint reads `env_name`.
pub fn other_endpoint_reads(
    config: &Value,
    env_name: &str,
    base_url: &str,
    own_provider: Option<&str>,
) -> bool {
    let reference = format!("${{{env_name}}}");
    let own = own_provider.and_then(|name| {
        config
            .get("providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get(name))
            .and_then(Value::as_object)
    });
    let mine = canonical_endpoint(base_url);
    credential_blocks(config).into_iter().any(|block| {
        if Some(block) == own {
            return false;
        }
        let reads = block
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim() == reference)
            || ["key_env", "api_key_env"]
                .iter()
                .any(|key| block.get(*key).and_then(Value::as_str) == Some(env_name));
        if !reads {
            return false;
        }
        let block_url = block_base_url(Some(block));
        !block_url.is_empty() && canonical_endpoint(&block_url) != mine
    })
}

/// Credential blocks paired with their config-key segments (for comment-preserving rewrites).
fn credential_blocks_with_paths(config: &Value) -> Vec<(Vec<String>, &Map<String, Value>)> {
    let mut blocks = Vec::new();
    let Some(root) = config.as_object() else {
        return blocks;
    };
    for key in ["model", "delegation"] {
        if let Some(block) = root.get(key).and_then(Value::as_object) {
            blocks.push((vec![key.to_owned()], block));
        }
    }
    for section in ["auxiliary", "providers"] {
        if let Some(map) = root.get(section).and_then(Value::as_object) {
            for (name, block) in map {
                if let Some(block) = block.as_object() {
                    blocks.push((vec![section.to_owned(), name.clone()], block));
                }
            }
        }
    }
    for section in ["custom_providers", "fallback_providers"] {
        if let Some(rows) = root.get(section).and_then(Value::as_array) {
            for (index, block) in rows.iter().enumerate() {
                if let Some(block) = block.as_object() {
                    blocks.push((vec![section.to_owned(), index.to_string()], block));
                }
            }
        }
    }
    if let Some(block) = root.get("fallback_model").and_then(Value::as_object) {
        blocks.push((vec!["fallback_model".to_owned()], block));
    }
    blocks
}

fn config_key_path(segments: &[String]) -> String {
    segments
        .iter()
        .map(|part| part.replace('\\', "\\\\").replace('.', "\\."))
        .collect::<Vec<_>>()
        .join(".")
}

fn endpoint_key_envs(config: &Value, base_url: &str) -> Vec<(String, bool)> {
    if base_url.trim().is_empty() {
        return Vec::new();
    }
    let wanted = canonical_endpoint(base_url);
    let mut found = Vec::new();
    for (_, block) in credential_blocks_with_paths(config) {
        let Some(name) = block.get("key_env").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !name.starts_with("HERMES_CUSTOM_") && !name.starts_with("HERMES_PROVIDER_") {
            continue;
        }
        let block_url = block_base_url(Some(block));
        if block_url.is_empty() || canonical_endpoint(&block_url) != wanted {
            continue;
        }
        let shared = other_endpoint_reads(config, name, base_url, None);
        found.push((name.to_owned(), shared));
    }
    found
}

/// Hermes-written `key_env` of a `providers` / `custom_providers` row already registered for
/// `base_url`, unless another endpoint also reads it (`known_endpoint_key_env`). User-chosen
/// variable names are never reused.
pub fn known_endpoint_key_env(config: &Value, base_url: &str) -> Option<String> {
    endpoint_key_envs(config, base_url)
        .into_iter()
        .find_map(|(name, shared)| (!shared).then_some(name))
}

/// Legacy host:port `key_env` names this endpoint's blocks share with another endpoint
/// (`shared_endpoint_key_envs`).
pub fn shared_endpoint_key_envs(config: &Value, base_url: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (name, shared) in endpoint_key_envs(config, base_url) {
        if shared && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Point every block of `text` for `base_url` whose `key_env` is `old_env` at `new_env`
/// (`repoint_endpoint_key_env`), preserving comments and unrelated blocks.
pub fn repoint_endpoint_key_env_text(
    text: &str,
    base_url: &str,
    old_env: &str,
    new_env: &str,
) -> anyhow::Result<String> {
    if old_env == new_env || base_url.trim().is_empty() {
        return Ok(text.to_owned());
    }
    let parsed = crate::document::parse_document(text)?;
    let wanted = canonical_endpoint(base_url);
    let mut paths = Vec::new();
    for (path, block) in credential_blocks_with_paths(&parsed) {
        if block.get("key_env").and_then(Value::as_str) != Some(old_env) {
            continue;
        }
        let block_url = block_base_url(Some(block));
        if !block_url.is_empty() && canonical_endpoint(&block_url) == wanted {
            paths.push(path);
        }
    }
    let mut updated = text.to_owned();
    for mut path in paths {
        path.push("key_env".to_owned());
        let key = config_key_path(&path);
        updated =
            crate::document::set_text(&updated, &key, &Value::String(new_env.to_owned()), false)?;
    }
    Ok(updated)
}

/// Base URL of the credential block at `parts` (for cross-endpoint write refusal).
pub fn config_path_base_url(parts: &[String], raw: &Value) -> String {
    let parts = literal_path(parts, raw);
    block_base_url(config_block(&parts, raw))
}

/// The value `config set` writes at `key` for a credential path: a literal string is replaced by
/// its `${VAR}` reference; references and non-strings are left untouched.
pub fn secret_ref_for(env_name: &str, value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    if text.trim().is_empty() || is_env_reference(value) {
        return value.clone();
    }
    Value::String(format!("${{{env_name}}}"))
}

// ---------------------------------------------------------------------------
// Secret reference resolution (`${VAR}`, `${env:VAR}`, `${vault:NAME}`, `${secret:NAME}`)
// ---------------------------------------------------------------------------

use std::fmt;
use std::path::{Path, PathBuf};

use crate::credentials::{self, ProfileEnv};
use crate::vault::{VaultError, VaultStore, register_secret_value};

/// Failure resolving a vault-backed secret reference. Messages never include secret values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretError {
    Vault(VaultError),
    NoProfile,
    InvalidReference(String),
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vault(error) => error.fmt(f),
            Self::NoProfile => write!(
                f,
                "vault secret reference requires an active profile (run with a profile selected)"
            ),
            Self::InvalidReference(detail) => write!(f, "invalid secret reference: {detail}"),
        }
    }
}

impl std::error::Error for SecretError {}

impl From<VaultError> for SecretError {
    fn from(error: VaultError) -> Self {
        Self::Vault(error)
    }
}

/// Parse the body of one `${...}` reference.
///
/// * `env:NAME` and bare `NAME` are environment references (existing behavior).
/// * `vault:NAME` and its `secret:NAME` alias are local profile-vault references.
/// * any other lowercase `source:NAME` prefix is left to the external source machinery and is
///   preserved verbatim, matching upstream.
pub fn reference_source(inner: &str) -> Result<Option<ReferenceSource>, SecretError> {
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(None);
    }
    if let Some(name) = inner.strip_prefix("env:") {
        let name = name.trim();
        return Ok((!name.is_empty()).then(|| ReferenceSource::Env(name.to_owned())));
    }
    for prefix in ["vault:", "secret:"] {
        if let Some(name) = inner.strip_prefix(prefix) {
            let name = name.trim();
            if name.is_empty() {
                return Err(SecretError::InvalidReference(
                    "empty vault secret name".to_owned(),
                ));
            }
            validate_vault_ref_name(name)?;
            return Ok(Some(ReferenceSource::Vault(name.to_owned())));
        }
    }
    if let Some((prefix, _)) = inner.split_once(':')
        && !prefix.is_empty()
        && prefix
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && prefix
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
    {
        return Ok(None);
    }
    Ok(Some(ReferenceSource::Env(inner.to_owned())))
}

fn validate_vault_ref_name(name: &str) -> Result<(), SecretError> {
    if name.len() > 256
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/'))
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
    {
        return Err(SecretError::InvalidReference(
            "invalid vault secret name (use letters, digits, '.', '_', '-' or '/')".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReferenceSource {
    Env(String),
    Vault(String),
}

/// Resolve `${VAR}` / `${env:VAR}` and `${vault:NAME}` / `${secret:NAME}` references.
///
/// Environment references keep the existing behavior: unresolved placeholders stay verbatim.
/// Vault references fail closed on a locked vault, missing key, decryption failure or absent
/// secret, and resolved values are registered for exact-value redaction.
#[derive(Clone)]
pub struct SecretResolver {
    root: Option<PathBuf>,
    env: Option<ProfileEnv>,
}

impl SecretResolver {
    pub fn for_profile(root: &Path) -> Self {
        Self {
            root: Some(root.to_path_buf()),
            env: Some(ProfileEnv::load(root)),
        }
    }

    pub fn from_active() -> Self {
        match credentials::active_root() {
            Some(root) => Self::for_profile(&root),
            None => Self {
                root: None,
                env: None,
            },
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    fn env_lookup(&self, name: &str) -> Option<String> {
        match &self.env {
            Some(env) => env.resolve(name, |var| std::env::var(var).ok()),
            None => credentials::get(name),
        }
    }

    fn vault_lookup(&self, name: &str) -> Result<String, SecretError> {
        let root = self
            .root
            .clone()
            .or_else(credentials::active_root)
            .ok_or(SecretError::NoProfile)?;
        let store = VaultStore::new(&root);
        let value = store.require(name)?;
        register_secret_value(&value);
        Ok(value)
    }

    /// Resolve all secret references in `text`.
    pub fn resolve_text(&self, text: &str) -> Result<String, SecretError> {
        if !text.contains("${") {
            return Ok(text.to_owned());
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return Ok(out);
            };
            let raw = &rest[start..start + 2 + end + 1];
            let inner = after[..end].trim();
            match reference_source(inner)? {
                None => out.push_str(raw),
                Some(ReferenceSource::Env(name)) => {
                    match self.env_lookup(&name).filter(|value| !value.is_empty()) {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(raw),
                    }
                }
                Some(ReferenceSource::Vault(name)) => {
                    let value = self.vault_lookup(&name)?;
                    out.push_str(&value);
                }
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Resolve vault selections in `text`, leaving env and external placeholders verbatim.
    pub fn resolve_vault_text(&self, text: &str) -> Result<String, SecretError> {
        if !text.contains("${") {
            return Ok(text.to_owned());
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return Ok(out);
            };
            let raw = &rest[start..start + 2 + end + 1];
            let inner = after[..end].trim();
            match reference_source(inner)? {
                Some(ReferenceSource::Vault(name)) => {
                    out.push_str(&self.vault_lookup(&name)?);
                }
                _ => out.push_str(raw),
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// Recursively resolve secret references in every string leaf of `value` (object keys are
    /// untouched), failing closed on the first vault error.
    pub fn resolve_value(&self, value: &mut serde_json::Value) -> Result<(), SecretError> {
        match value {
            serde_json::Value::String(text) => {
                *text = self.resolve_text(text)?;
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.resolve_value(item)?;
                }
            }
            serde_json::Value::Object(map) => {
                for item in map.values_mut() {
                    self.resolve_value(item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Resolve one optional value (None stays None).
    pub fn resolve_optional(&self, value: &mut Option<String>) -> Result<(), SecretError> {
        if let Some(text) = value {
            *text = self.resolve_text(text)?;
        }
        Ok(())
    }
}

/// Resolve all secret references in a JSON value using the profile root (or the active profile
/// when `root` is `None`).
pub fn resolve_value_for_profile(
    root: Option<&Path>,
    value: &mut serde_json::Value,
) -> Result<(), SecretError> {
    match root {
        Some(root) => SecretResolver::for_profile(root).resolve_value(value),
        None => SecretResolver::from_active().resolve_value(value),
    }
}

/// Resolve references in a single string.
pub fn resolve_text_for_profile(root: Option<&Path>, text: &str) -> Result<String, SecretError> {
    match root {
        Some(root) => SecretResolver::for_profile(root).resolve_text(text),
        None => SecretResolver::from_active().resolve_text(text),
    }
}

/// Check every embedded vault reference in a JSON document, returning safe diagnostics without
/// aborting at the first failure. Used by `config check` / `doctor`.
pub fn check_vault_references(
    root: Option<&Path>,
    value: &serde_json::Value,
) -> Vec<(String, String, String)> {
    let resolver = match root {
        Some(root) => SecretResolver::for_profile(root),
        None => SecretResolver::from_active(),
    };
    let mut diagnostics = Vec::new();
    for (path, raw) in crate::vault::embedded_vault_references(value) {
        if let Err(error) = resolver.resolve_text(&raw) {
            diagnostics.push((path, raw, error.to_string()));
        }
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document;
    use serde_json::json;

    #[test]
    fn env_names_match_upstream_conventions() {
        assert_eq!(model_api_key_env(), "HERMES_MODEL_API_KEY");
        assert_eq!(aux_api_key_env("vision"), "AUXILIARY_VISION_API_KEY");
        assert_eq!(aux_api_key_env("my_task"), "AUXILIARY_MY_TASK_API_KEY");
        assert_eq!(aux_api_key_env("delegation"), "HERMES_DELEGATION_API_KEY");
        assert!(aux_api_key_env("My_Task").starts_with("AUXILIARY_MY_TASK_"));
        assert!(aux_api_key_env("My_Task").ends_with("_API_KEY"));
        assert_ne!(aux_api_key_env("My_Task"), aux_api_key_env("my_task"));
    }

    #[test]
    fn endpoint_and_provider_names_are_hashed_and_distinct() {
        assert!(
            endpoint_api_key_env("http://localhost:11434/v1")
                .starts_with("HERMES_CUSTOM_LOCALHOST_11434_")
        );
        assert_ne!(
            endpoint_api_key_env("http://h:9/old/v1"),
            endpoint_api_key_env("http://h:9/new/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://my-host.com/v1"),
            endpoint_api_key_env("https://my.host.com/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://a.com/x_y/v1"),
            endpoint_api_key_env("https://a.com/x/y/v1")
        );
        assert_ne!(
            endpoint_api_key_env("https://a.com:8443/v1"),
            endpoint_api_key_env("https://a.com/8443")
        );
        assert_ne!(
            provider_name_key_env("my-host"),
            provider_name_key_env("my_host")
        );
    }

    #[test]
    fn config_paths_classify_credentials() {
        let raw = json!({
            "providers": {"lab.example": {"base_url": "https://lab.example/v1"}},
            "custom_providers": [
                {"name": "a", "base_url": "https://a.example/v1"},
                {"name": "one"},
            ],
        });
        let parts = document::split_key_path("providers.lab.example.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(provider_name_key_env("lab.example"))
        );
        let parts = document::split_key_path("custom_providers.0.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(endpoint_api_key_env("https://a.example/v1"))
        );
        let parts = document::split_key_path("custom_providers.1.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some(provider_name_key_env("one"))
        );
        let parts = document::split_key_path("model.api_key").unwrap();
        assert_eq!(
            config_path_api_key_env(&parts, &raw),
            Some("HERMES_MODEL_API_KEY".to_owned())
        );
    }

    #[test]
    fn known_shared_and_repointed_endpoint_key_envs() {
        let raw = json!({
            "providers": {
                "lab": {"base_url": "https://lab.example/v1", "key_env": "HERMES_CUSTOM_LAB_V1_OLD_API_KEY"}
            },
            "custom_providers": [
                {"name": "Lab", "base_url": "https://lab.example/v1", "key_env": "HERMES_CUSTOM_LAB_V1_OLD_API_KEY"},
                {"name": "Other", "base_url": "https://other.example/v1", "key_env": "HERMES_CUSTOM_LAB_V1_OLD_API_KEY"}
            ]
        });
        assert_eq!(known_endpoint_key_env(&raw, "https://lab.example/v1"), None);
        assert_eq!(
            shared_endpoint_key_envs(&raw, "https://lab.example/v1"),
            vec!["HERMES_CUSTOM_LAB_V1_OLD_API_KEY".to_owned()]
        );

        let solo = json!({
            "custom_providers": [
                {"name": "Lab", "base_url": "https://lab.example/v1", "key_env": "HERMES_CUSTOM_LAB_12345678_API_KEY"},
                {"name": "Other", "base_url": "https://other.example/v1", "key_env": "OPENAI_API_KEY"}
            ]
        });
        assert_eq!(
            known_endpoint_key_env(&solo, "https://lab.example:443/v1/"),
            Some("HERMES_CUSTOM_LAB_12345678_API_KEY".to_owned())
        );
        assert!(shared_endpoint_key_envs(&solo, "https://lab.example/v1").is_empty());
        assert_eq!(
            known_endpoint_key_env(&solo, "https://missing.example"),
            None
        );

        let text = "model:\n  provider: custom\nproviders:\n  lab:\n    base_url: https://lab.example/v1\n    key_env: HERMES_CUSTOM_LAB_V1_OLD_API_KEY\n    # keep this comment\n  other:\n    base_url: https://other.example/v1\n    key_env: HERMES_CUSTOM_LAB_V1_OLD_API_KEY\n";
        let repointed = repoint_endpoint_key_env_text(
            text,
            "https://lab.example/v1",
            "HERMES_CUSTOM_LAB_V1_OLD_API_KEY",
            "HERMES_CUSTOM_LAB_V1_NEW_API_KEY",
        )
        .unwrap();
        assert!(repointed.contains("# keep this comment"), "{repointed}");
        let parsed = document::parse_document(&repointed).unwrap();
        assert_eq!(
            parsed["providers"]["lab"]["key_env"],
            "HERMES_CUSTOM_LAB_V1_NEW_API_KEY"
        );
        assert_eq!(
            parsed["providers"]["other"]["key_env"],
            "HERMES_CUSTOM_LAB_V1_OLD_API_KEY"
        );
    }

    #[test]
    fn secret_reference_syntax_classifies_sources() {
        assert_eq!(
            reference_source("env:FOO").unwrap(),
            Some(ReferenceSource::Env("FOO".to_owned()))
        );
        assert_eq!(
            reference_source("FOO").unwrap(),
            Some(ReferenceSource::Env("FOO".to_owned()))
        );
        assert_eq!(
            reference_source("vault:api/key").unwrap(),
            Some(ReferenceSource::Vault("api/key".to_owned()))
        );
        assert_eq!(
            reference_source("secret:api-key").unwrap(),
            Some(ReferenceSource::Vault("api-key".to_owned()))
        );
        assert_eq!(reference_source("bitwarden:ITEM").unwrap(), None);
        assert!(matches!(
            reference_source("vault:"),
            Err(SecretError::InvalidReference(_))
        ));
        assert!(matches!(
            reference_source("vault:bad name"),
            Err(SecretError::InvalidReference(_))
        ));
    }

    #[test]
    fn vault_refs_resolve_fail_closed_and_env_placeholders_stay_verbatim() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        std::fs::write(profile.join(".env"), "BASE=from-file\n").unwrap();
        crate::vault::VaultStore::new(profile)
            .set("provider/api_key", "vault-secret-value-1")
            .unwrap();
        let resolver = SecretResolver::for_profile(profile);
        assert_eq!(
            resolver
                .resolve_text("Bearer ${vault:provider/api_key} / ${env:MISSING} / ${BASE}")
                .unwrap(),
            "Bearer vault-secret-value-1 / ${env:MISSING} / from-file"
        );
        assert_eq!(
            resolver.resolve_text("${secret:provider/api_key}").unwrap(),
            "vault-secret-value-1"
        );
        let missing = resolver.resolve_text("${vault:absent}").unwrap_err();
        assert!(missing.to_string().contains("missing"));
        assert!(!missing.to_string().contains("vault-secret-value-1"));

        crate::vault::VaultStore::new(profile).lock().unwrap();
        let locked = resolver
            .resolve_text("${vault:provider/api_key}")
            .unwrap_err();
        assert!(matches!(locked, SecretError::Vault(VaultError::Locked)));
        assert!(locked.to_string().contains("locked"));
        crate::vault::VaultStore::new(profile).unlock().unwrap();

        let mut value = json!({
            "model": {"api_key": "${vault:provider/api_key}"},
            "headers": {"Authorization": "Bearer ${env:BASE}"},
            "untouched": 3,
        });
        resolve_value_for_profile(Some(profile), &mut value).unwrap();
        assert_eq!(value["model"]["api_key"], "vault-secret-value-1");
        assert_eq!(value["headers"]["Authorization"], "Bearer from-file");
        assert_eq!(value["untouched"], 3);

        let diagnostics = check_vault_references(
            Some(profile),
            &json!({"a": "${vault:absent}", "b": "${vault:provider/api_key}"}),
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].0, "a");
        assert!(!diagnostics[0].2.contains("vault-secret-value-1"));
    }

    #[test]
    fn model_provider_mcp_and_config_fields_resolve_secret_refs() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let store = crate::vault::VaultStore::new(profile);
        store.set("model_key", "model-secret-value").unwrap();
        store.set("mcp_token", "mcp-secret-value").unwrap();
        let raw = "model:\n  default: test-model\n  provider: custom\n  base_url: https://example.invalid/v1\n  api_key: ${vault:model_key}\ncustom_providers:\n  - name: box\n    base_url: https://box.invalid/v1\n    api_key: ${vault:model_key}\nmcp_servers:\n  demo:\n    command: npx\n    env:\n      TOKEN: ${vault:mcp_token}\n";
        let merged = crate::document::merged_config_for_profile(profile, raw).unwrap();
        assert_eq!(merged["model"]["api_key"], "model-secret-value");
        assert_eq!(
            merged["mcp_servers"]["demo"]["env"]["TOKEN"],
            "mcp-secret-value"
        );
        let model = crate::model::ModelConfig::parse_for_profile(profile, raw).unwrap();
        assert_eq!(model.native.api_key.as_deref(), Some("model-secret-value"));
        assert_eq!(
            model.custom_providers.entries[0].api_key.as_deref(),
            Some("model-secret-value")
        );
        // Tampered/missing vault fails closed on all config surfaces.
        store.remove("model_key").unwrap();
        let error = crate::document::merged_config_for_profile(profile, raw).unwrap_err();
        assert!(error.to_string().contains("missing"));
        assert!(!error.to_string().contains("model-secret-value"));
        assert!(crate::model::ModelConfig::parse_for_profile(profile, raw).is_err());
    }

    #[test]
    fn explicit_references_are_kept() {
        assert_eq!(
            secret_ref_for("HERMES_MODEL_API_KEY", &json!("${MY_OWN_KEY}")),
            json!("${MY_OWN_KEY}")
        );
        assert_eq!(
            secret_ref_for("HERMES_MODEL_API_KEY", &json!("sk-secret")),
            json!("${HERMES_MODEL_API_KEY}")
        );
        assert!(is_env_reference(&json!("${env:FOO}")));
        assert!(!is_env_reference(&json!("prefix ${FOO}")));
    }
}
