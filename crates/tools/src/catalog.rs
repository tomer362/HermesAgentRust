//! Model-facing `manage_catalog` tool: desktop catalog search and install-through-the-card for
//! plugins and skills.
//!
//! Mirrors upstream `tools/connectors/catalog_tool.py` at the pinned commit for argument parsing,
//! the desktop-card gate, result rows and the single-card install round-trip. This bounded port
//! reads the profile's existing plugin and skill stores (`plugins/` manifests and profile skills)
//! as the local catalog. Installing a known local plugin enables it in `plugins.enabled`;
//! cloning/installing from the remote plugin catalog or skills hub remains a recorded gap (rows
//! that cannot be resolved locally fail before any card is shown).

use std::path::Path;
use std::sync::Arc;

use hermes_config::document as doc;
use serde_json::{Map, Value, json};

use crate::desktop_ui::{DesktopBackend, NoDesktop};
use crate::plugins::discover_plugins;
use crate::profile_store;

pub const TOOL: &str = "manage_catalog";
pub const ACTIONS: [&str; 2] = ["search", "install"];
pub const ITEM_KINDS: [&str; 2] = ["plugin", "skill"];
const SEARCH_LIMIT: usize = 10;

pub const NOT_HERE: &str = "manage_catalog is available only in the Hermes desktop app, where the approval card can be drawn. Tell the user to install from a terminal instead: `hermes plugins install <id>` for a plugin, `hermes skills install <id>` for a skill.";

const NOTE: &str = "Settled once; do not re-offer a row the user skipped. Each installed row names target_profile: its tools and skills are live now in that profile's open chats and in every new chat of it; they are callable in this chat only when this chat runs in that profile. A failed row carries the reason in detail.";

const TOP_KEYS: [&str; 5] = ["action", "kind", "query", "items", "reason"];
const ITEM_KEYS: [&str; 2] = ["kind", "id"];

pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Find and install Hermes catalog plugins and hub skills for the user. 'search' lists matches (id, kind, display, tier, platforms, installed) and changes nothing. 'install' shows the user one approval card with a row per item and blocks until every row is installed, skipped or failed, or the card is closed; the host installs each approved row into this chat's profile at the catalog's reviewed version, and turns on a catalog plugin that is installed but not enabled. Pass only catalog ids exactly as 'search' returns them; the host decides the source, version, profile and settings, and the user can change them on the card. Offer an install only for something the user asked for or agreed to.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ACTIONS},
                "kind": {"type": "string", "enum": ITEM_KINDS, "description": "search only: limit results to plugins or skills."},
                "query": {"type": "string", "description": "search only: words to match; empty lists plugins."},
                "items": {
                    "type": "array",
                    "description": "install only: the catalog items to offer, one card row each.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "enum": ITEM_KINDS},
                            "id": {"type": "string", "description": "Catalog id as 'search' returns it."}
                        },
                        "required": ["kind", "id"],
                        "additionalProperties": false
                    }
                },
                "reason": {"type": "string", "description": "install only: one line on why these are offered."}
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

pub struct CatalogTool {
    pub profile: std::path::PathBuf,
    pub backend: Arc<dyn DesktopBackend>,
}

impl CatalogTool {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            backend: Arc::new(NoDesktop),
        }
    }

    pub fn with_backend(&self, backend: Arc<dyn DesktopBackend>) -> Self {
        Self {
            profile: self.profile.clone(),
            backend,
        }
    }

    pub fn definition(&self) -> Value {
        definition()
    }

    pub fn requests_effect(&self, args: &Value) -> bool {
        args.get("action").and_then(Value::as_str).map(str::trim) != Some("search")
    }

    pub fn invoke(&self, arguments: &Value) -> String {
        if let Some(error) = check_args(arguments) {
            return tool_error(&error);
        }
        if !self.backend.available() {
            return tool_error(NOT_HERE);
        }
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if action == "search" {
            let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
            let kind = arguments.get("kind").and_then(Value::as_str);
            return search(&self.profile, query, kind).to_string();
        }
        let items: Vec<(String, String)> = arguments
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                let mut seen = std::collections::HashSet::new();
                items
                    .iter()
                    .filter_map(|item| {
                        let kind = item.get("kind").and_then(Value::as_str)?.trim().to_owned();
                        let id = item.get("id").and_then(Value::as_str)?.trim().to_owned();
                        seen.insert((kind.clone(), id.clone()))
                            .then_some((kind, id))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.install(&items)
    }

    fn install(&self, items: &[(String, String)]) -> String {
        let profile_name = profile_name(&self.profile);
        let mut rows: Vec<Value> = Vec::new();
        let mut pending: Vec<usize> = Vec::new();
        for (kind, id) in items {
            match resolve_item(&self.profile, kind, id) {
                Ok(row) => {
                    if row["state"] == json!("pending") {
                        pending.push(rows.len());
                    }
                    rows.push(row);
                }
                Err((detail, display, platforms)) => rows.push(json!({
                    "name": id,
                    "kind": kind,
                    "action": "install",
                    "state": "failed",
                    "display": display,
                    "platforms": platforms,
                    "detail": detail,
                })),
            }
        }
        let op_id = format!("catalog-{}", uuid::Uuid::new_v4().simple());
        if pending.is_empty() {
            return json!({
                "op_id": op_id,
                "targets": rows,
                "settled_by": "all_resolved",
            })
            .to_string();
        }
        let card_targets: Vec<Value> = pending
            .iter()
            .map(|&index| {
                let row = &rows[index];
                json!({
                    "name": row["name"],
                    "kind": row["kind"],
                    "action": "install",
                    "state": "pending",
                    "display": row["display"],
                    "platforms": row["platforms"],
                })
            })
            .collect();
        let payload = json!({"op_id": op_id, "targets": card_targets});
        let reply = match self.backend.connection_card(payload) {
            Ok(reply) => reply,
            Err(error) => return tool_error(format!("Failed to show the catalog card: {error}")),
        };
        let Some(reply) = reply else {
            for &index in &pending {
                rows[index]["state"] = json!("not_connected");
            }
            return json!({
                "op_id": op_id,
                "targets": rows,
                "settled_by": "deadline",
                "note": NOTE,
            })
            .to_string();
        };
        let answers: Map<String, Value> = reply
            .get("targets")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        let name = entry
                            .get("name")
                            .and_then(Value::as_str)?
                            .trim()
                            .to_lowercase();
                        Some((name, entry.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for &index in &pending {
            let row = &mut rows[index];
            let name = row["name"].as_str().unwrap_or("").to_lowercase();
            let kind = row["kind"].as_str().unwrap_or("").to_owned();
            let id = row["name"].as_str().unwrap_or("").to_owned();
            let status = answers
                .get(&name)
                .and_then(|entry| entry.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            match status.as_str() {
                "skipped" => {
                    row["state"] = json!("skipped");
                }
                "approved" => match install_approved(&self.profile, &kind, &id) {
                    Ok((detail, tools)) => {
                        row["state"] = json!("connected");
                        row["target_profile"] = json!(profile_name);
                        row["detail"] = json!(detail);
                        row["tools"] = json!(tools);
                    }
                    Err(detail) => {
                        row["state"] = json!("failed");
                        row["detail"] = json!(detail);
                    }
                },
                _ => {
                    row["state"] = json!("not_connected");
                }
            }
        }
        let resolved = rows.iter().all(|row| {
            matches!(
                row["state"].as_str(),
                Some("connected" | "skipped" | "failed")
            )
        });
        json!({
            "op_id": op_id,
            "targets": rows,
            "settled_by": if resolved { "all_resolved" } else { "continue" },
            "note": NOTE,
        })
        .to_string()
    }
}

fn check_args(args: &Value) -> Option<String> {
    let Some(object) = args.as_object() else {
        return Some("manage_catalog arguments must be an object.".to_owned());
    };
    let mut unknown: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| !TOP_KEYS.contains(key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Some(format!(
            "unknown parameter(s) {}: manage_catalog takes action, kind, query, items and reason. The host decides source, version, profile and settings.",
            unknown.join(", ")
        ));
    }
    let action = object.get("action").and_then(Value::as_str);
    if !action.is_some_and(|action| ACTIONS.contains(&action)) {
        return Some(format!("action must be one of {}.", ACTIONS.join(", ")));
    }
    if let Some(kind) = object.get("kind").filter(|value| !value.is_null())
        && !kind.as_str().is_some_and(|kind| ITEM_KINDS.contains(&kind))
    {
        return Some(format!("kind must be one of {}.", ITEM_KINDS.join(", ")));
    }
    if action == Some("search") {
        return None;
    }
    let items = object.get("items");
    let Some(items) = items
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    else {
        return Some(
            "install needs 'items': [{\"kind\": \"plugin\", \"id\": \"<catalog id>\"}, ...]."
                .to_owned(),
        );
    };
    for item in items {
        let Some(item_object) = item.as_object() else {
            return Some("every item is an object {kind, id}.".to_owned());
        };
        let mut extra: Vec<&str> = item_object
            .keys()
            .map(String::as_str)
            .filter(|key| !ITEM_KEYS.contains(key))
            .collect();
        extra.sort_unstable();
        if !extra.is_empty() {
            return Some(format!(
                "unknown item field(s) {}: an item is {{kind, id}}. The host decides source, version, profile and settings.",
                extra.join(", ")
            ));
        }
        let kind_ok = item_object
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| ITEM_KINDS.contains(&kind));
        let id_ok = item_object
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        if !kind_ok || !id_ok {
            return Some("every item needs kind (plugin or skill) and a non-empty id.".to_owned());
        }
    }
    None
}

fn profile_name(profile: &Path) -> String {
    profile
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| "default".to_owned())
}

fn display_name(identifier: &str) -> String {
    let leaf = identifier.rsplit('/').next().unwrap_or(identifier);
    let words: Vec<String> = leaf
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str().to_lowercase()),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        identifier.to_owned()
    } else {
        words.join(" ")
    }
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

fn normalized_platform(platform: &str) -> String {
    match platform.trim().to_ascii_lowercase().as_str() {
        "windows" => "win32".to_owned(),
        "macos" => "darwin".to_owned(),
        other => other.to_owned(),
    }
}

fn tokens_match(text: &str, query: &str) -> bool {
    let text = text.to_lowercase();
    query
        .split_whitespace()
        .all(|token| text.contains(&token.to_lowercase()))
}

fn plugin_rows(profile: &Path, query: &str) -> Vec<Value> {
    let (manifests, _) = discover_plugins(profile);
    manifests
        .into_iter()
        .filter(|manifest| {
            query.trim().is_empty()
                || tokens_match(&manifest.name, query)
                || tokens_match(&manifest.description, query)
                || tokens_match(&manifest.key, query)
        })
        .take(SEARCH_LIMIT)
        .map(|manifest| {
            let tier = manifest
                .raw
                .get("tier")
                .and_then(Value::as_str)
                .unwrap_or("community");
            let platforms: Vec<String> = manifest
                .raw
                .get("platforms")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "id": manifest.name,
                "kind": "plugin",
                "display": display_name(&manifest.name),
                "tier": tier,
                "platforms": platforms,
                "installed": true,
            })
        })
        .collect()
}

fn skill_rows(profile: &Path, query: &str) -> Vec<Value> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    let Ok(rows) = crate::skills_list::catalog_for_dashboard(profile) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter(|row| {
            let name = row.get("name").and_then(Value::as_str).unwrap_or("");
            let description = row.get("description").and_then(Value::as_str).unwrap_or("");
            tokens_match(name, query) || tokens_match(description, query)
        })
        .take(SEARCH_LIMIT)
        .map(|row| {
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let provenance = row
                .get("provenance")
                .and_then(Value::as_str)
                .unwrap_or("community");
            let tier = if matches!(provenance, "official" | "hub" | "builtin") {
                "official"
            } else {
                "community"
            };
            json!({
                "id": name,
                "kind": "skill",
                "display": name,
                "tier": tier,
                "platforms": [],
                "installed": true,
            })
        })
        .collect()
}

pub fn search(profile: &Path, query: &str, kind: Option<&str>) -> Value {
    let mut rows = Vec::new();
    if kind.is_none_or(|kind| kind == "plugin") {
        rows.extend(plugin_rows(profile, query));
    }
    if kind.is_none_or(|kind| kind == "skill") {
        rows.extend(skill_rows(profile, query));
    }
    json!({"results": rows, "installed_in": profile_name(profile)})
}

type Resolved = Result<Value, (String, String, Vec<String>)>;

fn resolve_item(profile: &Path, kind: &str, id: &str) -> Resolved {
    let (manifests, _) = discover_plugins(profile);
    if kind == "plugin" {
        let Some(manifest) = manifests
            .iter()
            .find(|manifest| manifest.name == id || manifest.key == id)
        else {
            return Err((
                format!("no catalog plugin '{id}' is known in this port's local catalog"),
                display_name(id),
                Vec::new(),
            ));
        };
        let platforms: Vec<String> = manifest
            .raw
            .get("platforms")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let display = display_name(&manifest.name);
        let current = current_platform();
        if !platforms.is_empty()
            && !platforms
                .iter()
                .any(|platform| normalized_platform(platform) == current)
        {
            return Err((
                format!(
                    "Plugin '{}' is unavailable on {current}; supported platforms: {}.",
                    manifest.name,
                    platforms.join(", ")
                ),
                display,
                platforms,
            ));
        }
        return Ok(json!({
            "name": manifest.name,
            "kind": "plugin",
            "action": "install",
            "state": "pending",
            "display": display,
            "platforms": platforms,
        }));
    }
    if kind == "skill" {
        let rows = crate::skills_list::catalog_for_dashboard(profile).unwrap_or_default();
        let found = rows.iter().any(|row| {
            row.get("name").and_then(Value::as_str) == Some(id)
                || row.get("path").and_then(Value::as_str) == Some(id)
        });
        if !found {
            return Err((
                format!("no hub skill '{id}' is known in this port's local store"),
                id.to_owned(),
                Vec::new(),
            ));
        }
        return Ok(json!({
            "name": id,
            "kind": "skill",
            "action": "install",
            "state": "pending",
            "display": id,
            "platforms": [],
        }));
    }
    Err((
        format!("kind must be one of {}.", ITEM_KINDS.join(", ")),
        id.to_owned(),
        Vec::new(),
    ))
}

fn install_approved(profile: &Path, kind: &str, id: &str) -> Result<(String, Vec<String>), String> {
    if kind == "skill" {
        return Ok(("already installed".to_owned(), Vec::new()));
    }
    let (manifests, _) = discover_plugins(profile);
    let manifest = manifests
        .iter()
        .find(|manifest| manifest.name == id || manifest.key == id)
        .ok_or_else(|| format!("no catalog plugin '{id}' is known in this profile"))?;
    let key = manifest.key.clone();
    let name = manifest.name.clone();
    let already = {
        let source = crate::profile_config::read_config(profile).unwrap_or_default();
        let config = doc::parse_document(&source).unwrap_or_else(|_| json!({}));
        let enabled = doc::get_path(&config, "plugins.enabled")
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        enabled.iter().filter_map(Value::as_str).any(|entry| {
            entry == key
                || entry == name
                || key.rsplit('/').next().is_some_and(|leaf| entry == leaf)
        })
    };
    if !already {
        let updated = profile_store::edit_config(profile, |source| {
            let config = doc::parse_document(source).unwrap_or_else(|_| json!({}));
            let mut enabled: Vec<String> = doc::get_path(&config, "plugins.enabled")
                .ok()
                .flatten()
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !enabled.iter().any(|entry| entry == &key || entry == &name) {
                enabled.push(key.clone());
            }
            let enabled_value = Value::Array(enabled.into_iter().map(Value::String).collect());
            let mut text = doc::set_text(source, "plugins.enabled", &enabled_value, false)?;
            if let Ok(config) = doc::parse_document(&text)
                && let Some(Value::Array(disabled)) =
                    doc::get_path(&config, "plugins.disabled").ok().flatten()
                && disabled.iter().any(|entry| {
                    entry
                        .as_str()
                        .is_some_and(|entry| entry == key || entry == name)
                })
            {
                let remaining: Vec<Value> = disabled
                    .iter()
                    .filter(|entry| {
                        !entry
                            .as_str()
                            .is_some_and(|entry| entry == key || entry == name)
                    })
                    .cloned()
                    .collect();
                text = doc::set_text(&text, "plugins.disabled", &Value::Array(remaining), false)?;
            }
            Ok(text)
        })
        .map_err(|error| format!("failed to enable plugin '{name}': {error}"))?;
        let _ = updated;
    }
    let detail = if already {
        "already enabled"
    } else {
        "enabled"
    };
    let tools = manifest.provides_tools.clone();
    Ok((detail.to_owned(), tools))
}

fn tool_error(message: impl AsRef<str>) -> String {
    json!({"error": message.as_ref()}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_validation_matches_upstream_contract() {
        assert!(check_args(&json!({"action": "search"})).is_none());
        assert!(
            check_args(&json!({"action": "install", "items": [{"kind": "plugin", "id": "x"}]}))
                .is_none()
        );
        let error = check_args(&json!({"action": "install", "items": [{"kind": "plugin", "id": "x"}], "profile": "work"})).unwrap();
        assert!(error.contains("unknown parameter(s) profile"), "{error}");
        let error = check_args(
            &json!({"action": "install", "items": [{"kind": "plugin", "id": "x", "sha": "x"}]}),
        )
        .unwrap();
        assert!(error.contains("unknown item field(s) sha"), "{error}");
        let error = check_args(&json!({"action": "install"})).unwrap();
        assert!(error.contains("install needs 'items'"), "{error}");
        let error =
            check_args(&json!({"action": "install", "items": [{"kind": "plugin", "id": " "}]}))
                .unwrap();
        assert!(error.contains("every item needs kind"), "{error}");
        let error = check_args(&json!({"action": "browse"})).unwrap();
        assert!(
            error.contains("action must be one of search, install."),
            "{error}"
        );
    }
}
