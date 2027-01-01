//! Persistent MCP tool-schema cache (upstream `tools/mcp/schema_cache.py`).
//!
//! Entries live in `<HERMES_HOME>/cache/mcp_schema_cache.json`, keyed by server name and a
//! fingerprint of the connection-defining config fields. SEP-2549 `ttlMs` hints expire a stale
//! entry on read; `written_at` anchors expiry and is refreshed on TTL'd rewrites.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::client::ListedTool;
use super::config::ServerConfig;

pub const CACHE_FILENAME: &str = "mcp_schema_cache.json";
static CACHE_LOCK: Mutex<()> = Mutex::new(());

/// Stable 16-hex fingerprint of the connection-defining parts of a config (command, args, url,
/// transport, sorted include/exclude lists). Mirrors upstream `config_fingerprint`.
pub fn config_fingerprint(config: &ServerConfig) -> String {
    let mut include = config.tool_filter.include.clone().unwrap_or_default();
    let mut exclude = config.tool_filter.exclude.clone();
    include.sort();
    exclude.sort();
    let payload = json!({
        "command": config.command,
        "args": config.args,
        "url": config.url,
        "transport": config.transport,
        "tools_include": include,
        "tools_exclude": exclude,
        "resources_enabled": config.resources_enabled,
        "prompts_enabled": config.prompts_enabled,
        "events_enabled": config.events_enabled,
        "resource_subscriptions": config.resource_subscriptions,
    });
    let raw = serde_json::to_string(&payload).unwrap_or_default();
    let digest = Sha256::digest(raw.as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn resolve_home(hermes_home: Option<&Path>) -> PathBuf {
    if let Some(home) = hermes_home {
        return home.to_path_buf();
    }
    if let Ok(home) = std::env::var("HERMES_HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home);
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".hermes")
}

pub fn cache_path(hermes_home: Option<&Path>) -> PathBuf {
    resolve_home(hermes_home).join("cache").join(CACHE_FILENAME)
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn load_all(path: &Path) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Map::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("cache"),
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    fs::rename(&temp, path)
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "cache path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("cache"),
        std::process::id()
    ));
    let mut file = fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temp, path)
}

/// Return the cached entry when the fingerprint matches and any SEP-2549 TTL still holds.
pub fn get_cached_entry(
    server_name: &str,
    fingerprint: &str,
    hermes_home: Option<&Path>,
) -> Option<Value> {
    let _guard = CACHE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let all = load_all(&cache_path(hermes_home));
    let entry = all.get(server_name)?.as_object()?;
    if entry.get("fingerprint").and_then(Value::as_str) != Some(fingerprint) {
        return None;
    }
    if let (Some(ttl_ms), Some(written_at)) = (
        entry.get("ttl_ms").and_then(Value::as_f64),
        entry.get("written_at").and_then(Value::as_f64),
    ) && (now_unix() - written_at) * 1000.0 >= ttl_ms
    {
        return None;
    }
    Some(Value::Object(entry.clone()))
}

/// Persist one server entry after a successful live connect or list_changed refresh. TTL'd
/// entries always rewrite so `written_at` advances on reconfirmation; byte-identical entries
/// without a TTL are skipped.
pub fn write_cache_entry(
    server_name: &str,
    fingerprint: &str,
    tools: &[Value],
    utility_tools: &[Value],
    ttl_ms: Option<f64>,
    cache_scope: Option<&str>,
    hermes_home: Option<&Path>,
) -> io::Result<()> {
    let mut entry = Map::new();
    entry.insert(
        "fingerprint".to_owned(),
        Value::String(fingerprint.to_owned()),
    );
    entry.insert("tools".to_owned(), Value::Array(tools.to_vec()));
    entry.insert(
        "utility_tools".to_owned(),
        Value::Array(utility_tools.to_vec()),
    );
    if let Some(ttl_ms) = ttl_ms.filter(|value| value.is_finite() && *value >= 0.0) {
        let ttl_value = if ttl_ms.fract() == 0.0 {
            json!(ttl_ms as i64)
        } else {
            json!(ttl_ms)
        };
        entry.insert("ttl_ms".to_owned(), ttl_value);
        entry.insert("written_at".to_owned(), json!(now_unix()));
    }
    if let Some(scope) = cache_scope.filter(|value| !value.is_empty()) {
        entry.insert("cache_scope".to_owned(), Value::String(scope.to_owned()));
    }
    let entry_value = Value::Object(entry);
    let _guard = CACHE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = cache_path(hermes_home);
    let mut all = load_all(&path);
    let has_ttl = entry_value.get("ttl_ms").is_some();
    if !has_ttl && all.get(server_name) == Some(&entry_value) {
        return Ok(());
    }
    all.insert(server_name.to_owned(), entry_value);
    let bytes = serde_json::to_vec(&Value::Object(all))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_private(&path, &bytes)
}

/// Serialize discovered tools into the upstream cache shape (`name`, `description`,
/// `inputSchema`, `annotations.readOnlyHint`).
pub fn tools_to_cache_rows(tools: &[ListedTool]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema.clone().unwrap_or_else(|| json!({})),
                "annotations": {"readOnlyHint": tool.read_only_hint},
            })
        })
        .collect()
}

/// Parse cached tool rows into [`ListedTool`] values; malformed entries are dropped.
pub fn tools_from_cache_entry(entry: &Value) -> Vec<ListedTool> {
    entry
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let object = item.as_object()?;
                    let name = object.get("name")?.as_str()?.to_owned();
                    if name.is_empty() {
                        return None;
                    }
                    let description = object
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let input_schema = object
                        .get("inputSchema")
                        .or_else(|| object.get("input_schema"))
                        .filter(|value| value.is_object())
                        .cloned();
                    let annotations = object
                        .get("annotations")
                        .filter(|value| value.is_object())
                        .cloned();
                    let read_only_hint = annotations
                        .as_ref()
                        .and_then(|value| {
                            value
                                .get("readOnlyHint")
                                .or_else(|| value.get("read_only_hint"))
                        })
                        .and_then(Value::as_bool)
                        == Some(true);
                    Some(ListedTool {
                        name,
                        description,
                        input_schema,
                        read_only_hint,
                        annotations,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn utility_tools_from_cache_entry(entry: &Value) -> Vec<Value> {
    entry
        .get("utility_tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Convenience: write the schema cache for `config` discovered from `tools` (+ utility specs).
pub fn write_server_cache(
    server_name: &str,
    config: &ServerConfig,
    tools: &[ListedTool],
    utility_tools: &[Value],
    ttl_ms: Option<f64>,
    cache_scope: Option<&str>,
) -> io::Result<()> {
    if config.hermes_home.is_none() && std::env::var_os("HERMES_HOME").is_none() {
        // Never surprise tests/embedders with writes into the real ~/.hermes unless a profile
        // home is configured explicitly.
        return Ok(());
    }
    let fingerprint = config_fingerprint(config);
    write_cache_entry(
        server_name,
        &fingerprint,
        &tools_to_cache_rows(tools),
        utility_tools,
        ttl_ms,
        cache_scope,
        config.hermes_home.as_deref(),
    )
}

/// Build utility cache rows from the configured/enabled capability selection.
pub fn utility_rows_for_config(
    server_name: &str,
    config: &ServerConfig,
    capabilities: Option<&Value>,
) -> Vec<Value> {
    let mut rows = Vec::new();
    let advertised = |family: &str| match capabilities.and_then(Value::as_object) {
        None => true,
        Some(map) => map.get(family).is_some_and(|value| !value.is_null()),
    };
    let mut add = |kind: super::client::UtilityKind| {
        let adapted = super::schema::adapt_utility_tool(server_name, kind);
        rows.push(json!({
            "schema": adapted.schema(),
            "handler_key": kind.tool_name(),
        }));
    };
    if config.resources_enabled && advertised("resources") {
        add(super::client::UtilityKind::ListResources);
        add(super::client::UtilityKind::ReadResource);
        let resources_subscribe = capabilities
            .and_then(|value| value.get("resources"))
            .and_then(|value| value.get("subscribe"))
            .and_then(Value::as_bool)
            == Some(true);
        if config.resource_subscriptions && resources_subscribe {
            add(super::client::UtilityKind::SubscribeResource);
            add(super::client::UtilityKind::UnsubscribeResource);
        }
    }
    if config.prompts_enabled && advertised("prompts") {
        add(super::client::UtilityKind::ListPrompts);
        add(super::client::UtilityKind::GetPrompt);
    }
    if config.events_enabled {
        add(super::client::UtilityKind::ListEventTypes);
        add(super::client::UtilityKind::SubscribeEvent);
        add(super::client::UtilityKind::UnsubscribeEvent);
    }
    rows
}

/// Tiny map helper used by callers/tests building cache entries.
pub fn empty_entry() -> BTreeMap<String, Value> {
    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_changes_only_on_connection_config() {
        let base = ServerConfig::for_command("npx");
        let mut changed_args = base.clone();
        changed_args.args = vec!["-y".to_owned(), "pkg".to_owned()];
        assert_eq!(config_fingerprint(&base), config_fingerprint(&base.clone()));
        assert_ne!(config_fingerprint(&base), config_fingerprint(&changed_args));
        let mut filtered = base.clone();
        filtered.tool_filter.include = Some(vec!["a".to_owned()]);
        assert_ne!(config_fingerprint(&base), config_fingerprint(&filtered));
        let mut enabled = base.clone();
        enabled.enabled = false;
        enabled.tool_timeout = std::time::Duration::from_secs(1);
        assert_eq!(config_fingerprint(&base), config_fingerprint(&enabled));
    }

    #[test]
    fn cache_round_trip_ttl_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let home = Some(dir.path());
        let tools = vec![json!({
            "name": "echo", "description": "Echo", "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true}
        })];
        write_cache_entry("srv", "fp1", &tools, &[], None, None, home).unwrap();
        let entry = get_cached_entry("srv", "fp1", home).unwrap();
        assert_eq!(tools_from_cache_entry(&entry).len(), 1);
        assert!(tools_from_cache_entry(&entry)[0].read_only_hint);
        assert!(get_cached_entry("srv", "other", home).is_none());
        assert!(get_cached_entry("missing", "fp1", home).is_none());
        write_cache_entry("ttl", "fp", &tools, &[], Some(0.0), Some("private"), home).unwrap();
        assert!(get_cached_entry("ttl", "fp", home).is_none());
        write_cache_entry(
            "ttl2",
            "fp",
            &tools,
            &[],
            Some(60_000.0),
            Some("private"),
            home,
        )
        .unwrap();
        let ttl_entry = get_cached_entry("ttl2", "fp", home).unwrap();
        assert_eq!(ttl_entry["cache_scope"], json!("private"));
        assert!(ttl_entry.get("written_at").is_some());
        std::fs::write(cache_path(home), "{not json").unwrap();
        assert!(get_cached_entry("srv", "fp1", home).is_none());
        write_cache_entry("srv", "fp1", &tools, &[], None, None, home).unwrap();
        assert!(get_cached_entry("srv", "fp1", home).is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(cache_path(home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
