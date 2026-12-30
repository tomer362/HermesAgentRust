//! Plugin hub / catalog RPCs (`plugins.list`, `plugins.manage`, `plugins.catalog.lookup`).
//!
//! Discovery reuses `hermes_tools::plugins::manifest` (the same scan as `hermes plugins list`),
//! enable/disable + settings persist to the profile `config.yaml`, and user installs under
//! `<profile>/plugins/` can be removed with their `.install-metadata.json` entry. Network/git
//! install, update and inspect flows are external and fail closed with the upstream `4019`/`5026`
//! errors. `plugins.catalog.lookup` reads the local/in-tree `plugin-catalog/*.yaml` plus
//! `removed.yaml` kill list (no live catalog fetch).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use hermes_config::document::{parse_document, set_text};
use hermes_config::profile_config::{read_config, write_config_text};
use hermes_tools::plugins::manifest::{
    PluginManifest, discover_plugins, enabled_selection, is_enabled,
};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;
use crate::settings;

const E_ACTION: i32 = 4019;
const E_NOT_FOUND: i32 = 4020;
const E_SETTING: i32 = 4021;
const E_OPERATION: i32 = 5026;

fn merged_config(profile_root: &Path) -> Value {
    settings::merged_profile_config(profile_root)
}

fn manifest_list(profile_root: &Path) -> (Vec<PluginManifest>, Value) {
    let (manifests, _) = discover_plugins(profile_root);
    (manifests, merged_config(profile_root))
}

fn legacy_row(manifest: &PluginManifest, enabled: bool) -> Value {
    json!({
        "name": manifest.name,
        "version": if manifest.version.is_empty() { "?" } else { manifest.version.as_str() },
        "enabled": enabled,
        "key": manifest.key,
        "tools": manifest.provides_tools.len(),
        "hooks": manifest.provides_hooks.len(),
        "commands": 0,
    })
}

fn setting_kind(spec: &Value) -> &'static str {
    let raw = spec
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("string")
        .to_ascii_lowercase();
    match raw.as_str() {
        "str" | "string" => "string",
        "int" | "integer" | "float" | "number" => "number",
        "bool" | "boolean" => "boolean",
        "enum" => "enum",
        "secret" => "secret",
        "list" | "array" | "dict" | "object" => "json",
        _ => "string",
    }
}

fn settings_schema(manifest: &PluginManifest, profile_root: &Path) -> Vec<Value> {
    let current = settings::merged_profile_config(profile_root)
        .get("plugins")
        .and_then(|plugins| plugins.get("entries"))
        .and_then(|entries| entries.get(&manifest.key))
        .and_then(|entry| entry.get("settings"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut rows = Vec::new();
    for (key, spec) in &manifest.config_schema {
        let kind = setting_kind(spec);
        let label = spec
            .get("label")
            .or_else(|| spec.get("title"))
            .and_then(Value::as_str)
            .unwrap_or(key);
        let description = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let required = spec
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut row = Map::new();
        row.insert("key".to_owned(), json!(key));
        row.insert("type".to_owned(), json!(kind));
        row.insert("label".to_owned(), json!(label));
        row.insert("description".to_owned(), json!(description));
        row.insert("required".to_owned(), json!(required));
        if kind == "secret" {
            let env = spec
                .get("env")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "HERMES_PLUGIN_{}_{}",
                        manifest.key.replace(['/', '-'], "_").to_ascii_uppercase(),
                        key.replace(['.', '-'], "_").to_ascii_uppercase()
                    )
                });
            let has_value = hermes_config::credentials::ProfileEnv::load_profile_only(profile_root)
                .resolve(&env, |_| None)
                .is_some();
            row.insert("env".to_owned(), json!(env));
            row.insert("has_value".to_owned(), json!(has_value));
        } else {
            if let Some(value) = current.get(key).or_else(|| spec.get("default")) {
                row.insert("value".to_owned(), value.clone());
            }
            if let Some(default) = spec.get("default") {
                row.insert("default".to_owned(), default.clone());
            }
            if let Some(choices) = spec
                .get("choices")
                .or_else(|| spec.get("enum"))
                .and_then(Value::as_array)
            {
                row.insert(
                    "choices".to_owned(),
                    Value::Array(choices.iter().map(|c| json!(c.to_string())).collect()),
                );
            }
        }
        rows.push(Value::Object(row));
    }
    rows
}

fn agent_row(manifest: &PluginManifest, enabled: bool, profile_root: &Path) -> Value {
    let has_desktop = manifest.dir.join("desktop").is_dir();
    json!({
        "name": manifest.name,
        "key": manifest.key,
        "version": if manifest.version.is_empty() { "?" } else { manifest.version.as_str() },
        "description": manifest.description,
        "source": manifest.source,
        "status": if enabled { "enabled" } else { "disabled" },
        "portable": manifest.portable,
        "install_dir": manifest.dir.to_string_lossy(),
        "has_desktop_half": has_desktop,
        "servers": [],
        "tools": manifest.provides_tools,
        "settings_schema": settings_schema(manifest, profile_root),
    })
}

fn find_manifest<'a>(manifests: &'a [PluginManifest], ident: &str) -> Option<&'a PluginManifest> {
    let ident = ident.trim();
    if ident.is_empty() {
        return None;
    }
    manifests
        .iter()
        .find(|manifest| manifest.key == ident)
        .or_else(|| {
            manifests
                .iter()
                .find(|manifest| manifest.identity_names().contains(ident))
        })
}

fn write_selection(
    profile_root: &Path,
    enabled: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
) -> Result<(), String> {
    let text = read_config(profile_root).unwrap_or_default();
    let enabled_value: Vec<Value> = enabled.iter().map(|name| json!(name)).collect();
    let disabled_value: Vec<Value> = disabled.iter().map(|name| json!(name)).collect();
    let text = set_text(&text, "plugins.enabled", &Value::Array(enabled_value), true)
        .map_err(|error| error.to_string())?;
    let text = set_text(
        &text,
        "plugins.disabled",
        &Value::Array(disabled_value),
        true,
    )
    .map_err(|error| error.to_string())?;
    write_config_text(profile_root, &text).map_err(|error| error.to_string())
}

fn list_legacy(profile_root: &Path) -> Value {
    let (manifests, config) = manifest_list(profile_root);
    let (enabled, disabled) = enabled_selection(&config);
    let rows: Vec<Value> = manifests
        .iter()
        .map(|manifest| legacy_row(manifest, is_enabled(manifest, &enabled, &disabled)))
        .collect();
    json!({"plugins": rows})
}

fn manage_list(profile_root: &Path) -> Value {
    let (manifests, config) = manifest_list(profile_root);
    let (enabled, disabled) = enabled_selection(&config);
    let rows: Vec<Value> = manifests
        .iter()
        .map(|manifest| {
            agent_row(
                manifest,
                is_enabled(manifest, &enabled, &disabled),
                profile_root,
            )
        })
        .collect();
    let user_count = manifests
        .iter()
        .filter(|manifest| manifest.source != "bundled")
        .count();
    json!({
        "plugins": rows,
        "user_count": user_count,
        "bundled_count": manifests.len() - user_count,
    })
}

fn manage_toggle(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let ident = params
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| RpcError::new(E_ACTION, "plugins.toggle requires a 'key' or 'name'"))?;
    let enable = params
        .get("enable")
        .map(Value::as_bool)
        .unwrap_or(Some(false))
        .unwrap_or(false);
    let (manifests, config) = manifest_list(profile_root);
    let Some(manifest) = find_manifest(&manifests, ident) else {
        return Err(RpcError::new(
            E_OPERATION,
            format!("plugins.toggle failed: plugin '{ident}' not found"),
        ));
    };
    let (mut enabled, mut disabled) = enabled_selection(&config);
    let was_enabled = is_enabled(manifest, &enabled, &disabled);
    let names = manifest.identity_names();
    if enable == was_enabled {
        return Ok(json!({
            "ok": true,
            "unchanged": true,
            "restart_required": false,
            "gateway_reloaded": false,
            "name": manifest.key,
            "plugin": agent_row(manifest, was_enabled, profile_root),
        }));
    }
    if enable {
        for name in &names {
            disabled.remove(name);
        }
        enabled.insert(manifest.key.clone());
    } else {
        for name in &names {
            enabled.remove(name);
        }
        disabled.insert(manifest.key.clone());
    }
    write_selection(profile_root, &enabled, &disabled)
        .map_err(|error| RpcError::new(E_OPERATION, format!("toggle failed: {error}")))?;
    let (manifests, _) = manifest_list(profile_root);
    let row = find_manifest(&manifests, &manifest.key)
        .map(|manifest| agent_row(manifest, enable, profile_root))
        .unwrap_or(Value::Null);
    Ok(json!({
        "ok": true,
        "unchanged": false,
        "restart_required": true,
        "gateway_reloaded": false,
        "name": manifest.key,
        "plugin": row,
    }))
}

fn remove_user_plugin(profile_root: &Path, name: &str) -> Result<Value, RpcError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(RpcError::new(E_ACTION, "plugins.remove requires a 'name'"));
    }
    if name.contains('/')
        || name.contains('\\')
        || name == "."
        || name == ".."
        || name.contains("..")
    {
        return Err(RpcError::new(
            E_OPERATION,
            format!("plugin '{name}' is not a user-installable path"),
        ));
    }
    let plugins_root = profile_root.join("plugins");
    let (manifests, _) = manifest_list(profile_root);
    let manifest = find_manifest(&manifests, name);
    let target = manifest
        .filter(|manifest| manifest.source != "entrypoint")
        .map(|manifest| manifest.dir.clone())
        .unwrap_or_else(|| plugins_root.join(name));
    let root_canonical = plugins_root
        .canonicalize()
        .unwrap_or_else(|_| plugins_root.clone());
    let target_canonical = target.canonicalize().unwrap_or_else(|_| target.clone());
    if !target_canonical.starts_with(&root_canonical)
        || target_canonical == root_canonical
        || !target_canonical.is_dir()
    {
        return Err(RpcError::new(
            E_OPERATION,
            format!("plugin '{name}' not found or not a user install"),
        ));
    }
    fs::remove_dir_all(&target_canonical)
        .map_err(|error| RpcError::new(E_OPERATION, format!("remove failed: {error}")))?;
    let metadata_path = plugins_root.join(".install-metadata.json");
    if let Ok(text) = fs::read_to_string(&metadata_path)
        && let Ok(Value::Object(mut metadata)) = serde_json::from_str::<Value>(&text)
    {
        let removed = metadata.remove(name).is_some()
            || manifest.is_some_and(|manifest| metadata.remove(&manifest.key).is_some())
            || metadata
                .remove(&manifest.map(|m| m.name.clone()).unwrap_or_default())
                .is_some();
        if removed || metadata_path.exists() {
            let _ = fs::write(
                &metadata_path,
                serde_json::to_string_pretty(&Value::Object(metadata)).unwrap_or_default() + "\n",
            );
        }
    }
    Ok(json!({"ok": true, "name": name}))
}

fn save_settings(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let key = params
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .ok_or_else(|| {
            RpcError::new(
                E_ACTION,
                "plugins.settings requires a 'key' and a 'values' mapping",
            )
        })?;
    let Some(values) = params.get("values").and_then(Value::as_object) else {
        return Err(RpcError::new(
            E_ACTION,
            "plugins.settings requires a 'key' and a 'values' mapping",
        ));
    };
    let (manifests, _) = manifest_list(profile_root);
    let Some(manifest) = find_manifest(&manifests, key) else {
        return Err(RpcError::new(
            E_NOT_FOUND,
            format!("plugin '{key}' not found"),
        ));
    };
    let mut text = read_config(profile_root).unwrap_or_default();
    let mut written = Vec::new();
    for (field, value) in values {
        let Some(spec) = manifest.config_schema.get(field) else {
            return Err(RpcError::new(
                E_SETTING,
                format!("'{field}' is not declared in the plugin's config_schema"),
            ));
        };
        let kind = setting_kind(spec);
        if kind == "secret" {
            return Err(RpcError::new(
                E_SETTING,
                format!("'{field}' is a secret; it is stored in .env, not config.yaml"),
            ));
        }
        let valid = match kind {
            "string" => value.is_string(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "enum" => {
                let choices: Vec<String> = spec
                    .get("choices")
                    .or_else(|| spec.get("enum"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.to_string().trim_matches('"').to_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                value
                    .as_str()
                    .is_some_and(|selected| choices.iter().any(|choice| choice == selected))
            }
            _ => true,
        };
        if !valid {
            return Err(RpcError::new(
                E_SETTING,
                format!("'{field}' should be {kind}"),
            ));
        }
        if field.split('.').any(|part| part.is_empty() || part == "..") {
            return Err(RpcError::new(
                E_SETTING,
                format!("'{field}' is not a valid plugin setting key"),
            ));
        }
        let path = format!("plugins.entries.{}.settings.{field}", manifest.key);
        text = set_text(&text, &path, value, true)
            .map_err(|error| RpcError::new(E_SETTING, error.to_string()))?;
        written.push(field.clone());
    }
    write_config_text(profile_root, &text)
        .map_err(|error| RpcError::new(E_SETTING, error.to_string()))?;
    let (manifests, config) = manifest_list(profile_root);
    let (enabled, disabled) = enabled_selection(&config);
    let row = find_manifest(&manifests, &manifest.key)
        .map(|manifest| {
            agent_row(
                manifest,
                is_enabled(manifest, &enabled, &disabled),
                profile_root,
            )
        })
        .unwrap_or(Value::Null);
    Ok(json!({
        "ok": true,
        "name": manifest.key,
        "written": written,
        "plugin": row,
    }))
}

fn auto_update(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let auto_apply = settings::get_value(profile_root, "plugins.auto_apply")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let check_hours = settings::get_value(profile_root, "plugins.auto_update_check_hours")
        .and_then(|value| value.as_f64())
        .unwrap_or(24.0);
    if let Some(enable) = params.get("enable").filter(|value| !value.is_null()) {
        let Some(enable) = enable.as_bool() else {
            return Err(RpcError::new(E_SETTING, "enable must be a boolean"));
        };
        settings::set_value(profile_root, "plugins.auto_apply", &json!(enable))
            .map_err(|error| RpcError::new(E_SETTING, error))?;
        return Ok(json!({"auto_apply": enable, "check_hours": check_hours}));
    }
    Ok(json!({"auto_apply": auto_apply, "check_hours": check_hours}))
}

fn unavailable_install(params: &Map<String, Value>, action: &str) -> Result<Value, RpcError> {
    let has_ident = ["identifier", "repo", "catalog_name"].iter().any(|key| {
        params
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    match action {
        "install" | "install_desktop" | "inspect" => {
            if !has_ident {
                return Err(RpcError::new(
                    E_ACTION,
                    format!("plugins.{action} requires 'identifier', 'repo', or 'catalog_name'"),
                ));
            }
            if action == "inspect" {
                return Ok(json!({
                    "ok": false,
                    "error": "plugin inspection requires source access unavailable in this port",
                    "warnings": [],
                }));
            }
            Err(RpcError::new(
                E_OPERATION,
                format!("plugin {action} requires network access unavailable in this port"),
            ))
        }
        "update" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(RpcError::new(E_ACTION, "plugins.update requires a 'name'"));
            }
            Err(RpcError::new(
                E_OPERATION,
                "plugin updates require network access unavailable in this port",
            ))
        }
        "remove_desktop" => {
            let name = params
                .get("name")
                .or_else(|| params.get("key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if name.is_empty() {
                return Err(RpcError::new(
                    E_ACTION,
                    "plugins.manage remove_desktop requires a 'name'",
                ));
            }
            Err(RpcError::new(
                E_OPERATION,
                "desktop plugin installs are not available in this port",
            ))
        }
        _ => Err(RpcError::new(
            E_OPERATION,
            "plugin operation is unavailable in this port",
        )),
    }
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "plugins.list" => Ok(list_legacy(profile_root)),
        "plugins.manage" => {
            let action = match params.get("action") {
                None | Some(Value::Null) => "list".to_owned(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
            };
            match action.as_str() {
                "list" => Ok(manage_list(profile_root)),
                "toggle" => manage_toggle(profile_root, params),
                "remove" => {
                    let name = params
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or_default();
                    remove_user_plugin(profile_root, name)
                }
                "settings" => save_settings(profile_root, params),
                "onboarding" => Ok(json!({"onboarding": []})),
                "presence" => {
                    if let Some(names) = params.get("names").filter(|value| !value.is_null())
                        && !names
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_string))
                    {
                        return Err(RpcError::new(
                            4000,
                            "invalid params for plugins.manage: names must be a list of strings",
                        )
                        .with_data(json!({"reason": "invalid_params"})));
                    }
                    Ok(json!({"presence": []}))
                }
                "auto_update" => auto_update(profile_root, params),
                "update_all" => Ok(json!({"results": [], "skipped": [], "current": 0})),
                "check" => Ok(
                    json!({"check_results": [], "plugins": manage_list(profile_root)["plugins"]}),
                ),
                "install" | "inspect" | "install_desktop" | "update" | "remove_desktop" => {
                    unavailable_install(params, &action)
                }
                other => Err(RpcError::new(
                    4000,
                    format!("unknown plugins action: {other}"),
                )),
            }
        }
        "plugins.catalog.lookup" => catalog_lookup(profile_root, params),
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}

// ── plugin catalog lookup ───────────────────────────────────────────────────

fn valid_catalog_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && !name.contains('/')
        && !name.contains('\\')
        && !name.to_ascii_lowercase().starts_with("http")
        && !name.to_ascii_lowercase().starts_with("git@")
        && !name.to_ascii_lowercase().starts_with("ssh://")
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

fn catalog_dir(profile_root: &Path) -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("HERMES_PLUGIN_CATALOG_DIR")
        && !value.is_empty()
    {
        let path = PathBuf::from(value);
        if path.is_dir() {
            return Some(path);
        }
    }
    let mut candidates = vec![profile_root.join("plugin-catalog")];
    if let Some(parent) = profile_root.parent()
        && let Some(state_root) = parent.parent()
    {
        candidates.push(state_root.join("plugin-catalog"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("plugin-catalog"));
    }
    candidates.into_iter().find(|path| path.is_dir())
}

fn normalize_repo(url: &str) -> String {
    let mut text = url.trim().to_ascii_lowercase();
    let replaced = if let Some((_, rest)) = text.split_once("://") {
        Some(rest.to_owned())
    } else if let Some((_, rest)) = text.split_once(':') {
        (!text.starts_with('/') && !rest.starts_with('/')).then(|| rest.to_owned())
    } else {
        None
    };
    if let Some(replaced) = replaced {
        text = replaced;
    }
    if let Some(rest) = text.strip_prefix("www.") {
        text = rest.to_owned();
    }
    let text = text
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    text.to_owned()
}

struct RemovedEntry {
    name: String,
    repo: String,
}

fn load_removed(dir: &Path) -> Vec<RemovedEntry> {
    let Ok(text) = fs::read_to_string(dir.join("removed.yaml")) else {
        return Vec::new();
    };
    let Ok(document) = parse_document(&text) else {
        return Vec::new();
    };
    let Some(items) = document.get("removed").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let name = object.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            let repo = object
                .get("repo")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            Some(RemovedEntry {
                name: name.to_owned(),
                repo,
            })
        })
        .collect()
}

fn catalog_lookup(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !valid_catalog_name(&name) {
        return Ok(json!({"status": "invalid_name"}));
    }
    let Some(dir) = catalog_dir(profile_root) else {
        return Ok(json!({"status": "unavailable"}));
    };
    let mut entries: Vec<(String, Value)> = Vec::new();
    let Ok(read_dir) = fs::read_dir(&dir) else {
        return Ok(json!({"status": "unavailable"}));
    };
    let mut files: Vec<PathBuf> = read_dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "yaml")
                && path.file_name().and_then(|name| name.to_str()) != Some("removed.yaml")
        })
        .collect();
    files.sort();
    for path in files {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(document) = parse_document(&text) else {
            continue;
        };
        let Some(object) = document.as_object() else {
            continue;
        };
        let Some(entry_name) = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let Some(repo) = object
            .get("repo")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
        else {
            continue;
        };
        let Some(sha) = object
            .get("sha")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|sha| {
                matches!(sha.len(), 40 | 64) && sha.chars().all(|ch| ch.is_ascii_hexdigit())
            })
        else {
            continue;
        };
        let subdir = object
            .get("subdir")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let tier = object
            .get("tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|tier| matches!(*tier, "official" | "verified" | "community"))
            .unwrap_or("community")
            .to_owned();
        let entry = json!({
            "name": entry_name,
            "repo": repo,
            "sha": sha,
            "subdir": subdir,
            "tier": tier,
        });
        entries.push((entry_name.to_owned(), entry));
    }
    if entries.is_empty() {
        return Ok(json!({"status": "unavailable"}));
    }
    let removed = load_removed(&dir);
    let Some((_, entry)) = entries.iter().find(|(entry_name, _)| entry_name == &name) else {
        return Ok(json!({"status": "unknown"}));
    };
    let entry_name = entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let entry_repo = entry
        .get("repo")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let repo_key = normalize_repo(entry_repo);
    let blocked = removed.iter().any(|removed| {
        removed.name == entry_name
            || (!removed.repo.is_empty() && normalize_repo(&removed.repo) == repo_key)
    });
    if blocked {
        return Ok(json!({"status": "unknown"}));
    }
    Ok(json!({"status": "found", "entry": entry}))
}
