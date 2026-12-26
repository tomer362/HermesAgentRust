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

/// Env pointers baked into generated service definitions on bundled installs
/// (upstream `hermes_cli/gateway_bundled_env.py::BUNDLED_RESOURCE_ENV_VARS`).
pub const BUNDLED_RESOURCE_ENV_VARS: [&str; 5] = [
    "HERMES_BUNDLED_PLUGINS",
    "HERMES_BUNDLED_SKILLS",
    "HERMES_BUNDLED_LOCALES",
    "HERMES_OPTIONAL_SKILLS",
    "HERMES_TUI_DIR",
];

const LEGACY_MANAGED_SYSTEM: &str = "nixos";
const IGNORED_MANAGED_VALUES: [&str; 2] = ["brew", "homebrew"];
const MANAGED_FALSE_VALUES: [&str; 4] = ["false", "0", "no", "off"];
const MANAGED_TRUE_VALUES: [&str; 3] = ["true", "1", "yes"];

/// The package manager owning this install, if any (upstream `get_managed_system`).
///
/// Signals: the `HERMES_MANAGED` environment variable (set by a service unit) or a `.managed`
/// marker in the profile home (interactive shells do not see the service env). An unreadable or
/// empty marker still counts as managed, matching upstream's legacy NixOS shape.
pub fn managed_system_with(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let from_env = env("HERMES_MANAGED")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let marker = match from_env {
        Some(value) => value,
        None => match fs::read_to_string(home.join(".managed")) {
            Ok(text) => text.trim().to_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            // An unreadable marker still counts as managed; keep the legacy empty-marker shape.
            Err(_) => String::new(),
        },
    };
    let lowered = marker.to_ascii_lowercase();
    if IGNORED_MANAGED_VALUES.contains(&lowered.as_str())
        || MANAGED_FALSE_VALUES.contains(&lowered.as_str())
    {
        return None;
    }
    if lowered.is_empty() || MANAGED_TRUE_VALUES.contains(&lowered.as_str()) {
        return Some(LEGACY_MANAGED_SYSTEM.to_owned());
    }
    Some(lowered)
}

/// Resolve the managed-install marker using the process environment.
pub fn managed_system_for(home: &Path) -> Option<String> {
    managed_system_with(home, &|name| std::env::var(name).ok())
}

/// Whether this install is owned by a package manager (refuses service definitions/edits).
pub fn is_managed_install(home: &Path) -> bool {
    managed_system_for(home).is_some()
}

/// Env overlay generated service definitions carry for managed/bundled installs:
/// the `HERMES_MANAGED` marker, the administrator-managed scope directory when present, and the
/// bundled-resource pointers (which a wrapper sets for interactive runs but launchd/systemd bypass).
pub fn service_env_overlay_with(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut overlay = BTreeMap::new();
    if let Some(system) = managed_system_with(home, env) {
        overlay.insert("HERMES_MANAGED".to_owned(), system);
    }
    if let Some(dir) = managed_dir() {
        overlay.insert("HERMES_MANAGED_DIR".to_owned(), dir.display().to_string());
    }
    for name in BUNDLED_RESOURCE_ENV_VARS {
        if let Some(value) = env(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        {
            overlay.insert(name.to_owned(), value);
        }
    }
    overlay
}

/// Resolve the service env overlay using the process environment.
pub fn service_env_overlay(home: &Path) -> BTreeMap<String, String> {
    service_env_overlay_with(home, &|name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_system_reads_env_and_marker_and_ignores_opt_outs() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let none = |_: &str| None;
        assert_eq!(managed_system_with(home, &none), None);

        let env = |name: &str| (name == "HERMES_MANAGED").then(|| "apt".to_owned());
        assert_eq!(managed_system_with(home, &env).as_deref(), Some("apt"));

        let false_env = |name: &str| (name == "HERMES_MANAGED").then(|| "false".to_owned());
        assert_eq!(managed_system_with(home, &false_env), None);
        let brew = |name: &str| (name == "HERMES_MANAGED").then(|| "Homebrew".to_owned());
        assert_eq!(managed_system_with(home, &brew), None);

        fs::write(home.join(".managed"), "nixos\n").unwrap();
        assert_eq!(managed_system_with(home, &none).as_deref(), Some("nixos"));

        fs::write(home.join(".managed"), "").unwrap();
        assert_eq!(managed_system_with(home, &none).as_deref(), Some("nixos"));
    }

    #[test]
    fn service_overlay_carries_managed_marker_and_bundled_pointers() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".managed"), "home-manager").unwrap();
        let env = |name: &str| match name {
            "HERMES_BUNDLED_PLUGINS" => Some("/opt/share/plugins".to_owned()),
            "HERMES_TUI_DIR" => Some("  ".to_owned()),
            _ => None,
        };
        let overlay = service_env_overlay_with(dir.path(), &env);
        assert_eq!(
            overlay.get("HERMES_MANAGED").map(String::as_str),
            Some("home-manager")
        );
        assert_eq!(
            overlay.get("HERMES_BUNDLED_PLUGINS").map(String::as_str),
            Some("/opt/share/plugins")
        );
        assert!(!overlay.contains_key("HERMES_TUI_DIR"));
    }
}
