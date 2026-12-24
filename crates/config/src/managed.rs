//! Administrator-managed configuration layer (upstream `hermes_cli/managed_scope.py`).
//!
//! `$HERMES_MANAGED_DIR` (or `/etc/hermes` when present) can hold a `config.yaml` whose values
//! are pinned over the user's settings and a `.env` whose values beat the profile `.env`. The
//! layer is read-only and fail-open: an absent or malformed managed file is ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::credentials;
use crate::document;

const DEFAULT_MANAGED_DIR: &str = "/etc/hermes";

/// Resolve the managed-scope directory, or `None` when no scope is present.
pub fn managed_dir() -> Option<PathBuf> {
    if let Ok(override_dir) = std::env::var("HERMES_MANAGED_DIR") {
        let override_dir = override_dir.trim();
        if !override_dir.is_empty() {
            let path = PathBuf::from(override_dir);
            return path.is_dir().then_some(path);
        }
    }
    let path = PathBuf::from(DEFAULT_MANAGED_DIR);
    path.is_dir().then_some(path)
}

/// Parsed managed `config.yaml`, or an empty map when absent or malformed.
pub fn load_managed_config() -> Map<String, Value> {
    let Some(dir) = managed_dir() else {
        return Map::new();
    };
    let Ok(text) = fs::read_to_string(dir.join("config.yaml")) else {
        return Map::new();
    };
    match document::parse_document(&text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Parsed managed `.env`, or an empty map when absent or malformed.
pub fn load_managed_env() -> BTreeMap<String, String> {
    let Some(dir) = managed_dir() else {
        return BTreeMap::new();
    };
    let Ok(text) = fs::read_to_string(dir.join(".env")) else {
        return BTreeMap::new();
    };
    credentials::parse_env_map(&text)
}

/// Dotted leaf keys pinned by the managed config (e.g. `model.default`).
pub fn managed_config_keys() -> BTreeSet<String> {
    let config = Value::Object(load_managed_config());
    let mut keys = BTreeSet::new();
    flatten_keys(&config, "", &mut keys);
    keys
}

fn flatten_keys(value: &Value, prefix: &str, keys: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_keys(child, &dotted, keys);
            }
        }
        _ if !prefix.is_empty() => {
            keys.insert(prefix.to_owned());
        }
        _ => {}
    }
}

pub fn is_key_managed(dotted_key: &str) -> bool {
    managed_config_keys().contains(dotted_key)
}

pub fn is_env_managed(name: &str) -> bool {
    load_managed_env().contains_key(name)
}

/// `<managed dir>/<filename>` for refusal messages.
pub fn managed_source(filename: &str) -> String {
    match managed_dir() {
        Some(dir) => dir.join(filename).display().to_string(),
        None => "the managed scope".to_owned(),
    }
}

pub fn pinned_terminal_backend() -> Option<String> {
    let mut empty = Value::Object(Map::new());
    apply_managed_overlay(&mut empty);
    let backend = empty.get("terminal")?.get("backend")?.as_str()?.trim();
    (!backend.is_empty()).then(|| backend.to_owned())
}

fn promote_bare_models(config: Value, managed: Value) -> (Value, Value) {
    let managed_model = managed
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let managed = if let Some(model) = managed_model {
        let mut managed = managed;
        let mut promoted = Map::new();
        promoted.insert("default".to_owned(), Value::String(model));
        managed["model"] = Value::Object(promoted);
        managed
    } else {
        managed
    };
    let managed_is_map = managed.get("model").is_some_and(Value::is_object);
    let config = if managed_is_map && config.get("model").and_then(Value::as_str).is_some() {
        let mut config = config;
        let model = config["model"].as_str().unwrap_or_default().to_owned();
        let mut promoted = Map::new();
        promoted.insert("default".to_owned(), Value::String(model));
        config["model"] = Value::Object(promoted);
        config
    } else {
        config
    };
    (config, managed)
}

/// Overlay administrator-pinned config values on top of an already-built config. Managed values
/// expand only against the process environment, so a user `${VAR}` cannot shadow a managed literal.
pub fn apply_managed_overlay(config: &mut Value) {
    let managed = load_managed_config();
    if managed.is_empty() {
        return;
    }
    let mut managed = Value::Object(managed);
    document::normalize_root_model_keys(&mut managed);
    let managed = credentials::expand_env_refs(&managed, |name| std::env::var(name).ok());
    let user = std::mem::replace(config, Value::Null);
    let (mut user, managed) = promote_bare_models(user, managed);
    document::deep_merge(&mut user, managed);
    *config = user;
}

/// Upstream `save_config` safety net: drop every leaf pinned by the managed config from a
/// structured config value, returning the removed dotted paths.
pub fn strip_managed_leaves(config: &mut Value) -> Vec<String> {
    let keys = managed_config_keys();
    let mut stripped = Vec::new();
    for key in keys {
        let present = document::get_path(config, &key).ok().flatten().is_some();
        if present && document::unset_path(config, &key).unwrap_or(false) {
            stripped.push(key);
        }
    }
    stripped
}

/// Strip managed-pinned leaves from raw `config.yaml` text while preserving comments and key
/// order (bulk migration writes use the same safety net as upstream `save_config`).
pub fn strip_managed_text(text: &str) -> anyhow::Result<(String, Vec<String>)> {
    let parsed = document::parse_document(text)?;
    let mut updated = text.to_owned();
    let mut stripped = Vec::new();
    for key in managed_config_keys() {
        if document::get_path(&parsed, &key).ok().flatten().is_none() {
            continue;
        }
        if let Some(next) = document::unset_text(&updated, &key)? {
            updated = next;
            stripped.push(key);
        }
    }
    Ok((updated, stripped))
}

/// Parse managed file helpers exposed for tests.
pub fn parse_managed_config_at(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    document::parse_document(&text).ok()
}
