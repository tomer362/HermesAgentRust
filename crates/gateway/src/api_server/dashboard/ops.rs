//! Authenticated dashboard operations, health diagnostics, security status/audit, egress/debug
//! info and bounded action endpoints.
//!
//! Bounded port of upstream `hermes_cli/web_routers/ops.py`, the diagnostic routes in
//! `hermes_cli/web_routers/status.py`, `hermes_cli/web_routers/config_env.py` `/api/egress/status`,
//! `hermes_cli/web_routers/actions.py` status tailing, and the `doctor`/`security`/`debug` CLI
//! surfaces. All handlers are authenticated by the existing dashboard gate; action output and
//! diagnostic text pass through forced secret/URL redaction. Network OSV scans, subprocess
//! spawning, debug paste uploads and destructive ops (backup/import/hooks/checkpoint prune) are
//! explicit gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::logs;
use super::redact::{redact_bounded_line, redact_text};
use super::{Principal, audit, json_error};
use hermes_config::credentials::ProfileEnv;
use hermes_config::document;
use hermes_config::memory_provider::{MemoryProviderConfig, provider_statuses};
use hermes_config::profile_config::read_config;
use hermes_tools::plugins::manifest::{discover_plugins, enabled_selection};

const MAX_DEBUG_KEYS: usize = 200;
const MAX_DEBUG_ENV_KEYS: usize = 200;
const MAX_SECURITY_COMPONENTS: usize = 256;
const MAX_CHECKPOINT_SESSIONS: usize = 500;
const MAX_CHECKPOINT_FILES: usize = 20_000;
const MAX_SKILL_SCAN_FILES: usize = 512;

static REQUIREMENT_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]+\])?\s*==\s*([A-Za-z0-9._+!-]+)\s*(?:;.*)?$",
    )
    .expect("requirement pin pattern")
});
static QUOTED_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"["']([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]+\])?\s*==\s*([A-Za-z0-9._+!-]+)(?:;.*)?["']"#,
    )
    .expect("quoted pin pattern")
});
static NPX_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(@[A-Za-z0-9._-]+/[A-Za-z0-9._-]+|[A-Za-z0-9._-]+)@([A-Za-z0-9._+-]+)$")
        .expect("npx pin pattern")
});
static UVX_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._-]*)==([A-Za-z0-9._+!-]+)$").expect("uvx pin pattern")
});

fn bounded_detail(text: impl AsRef<str>) -> String {
    redact_bounded_line(text.as_ref(), 512)
}

fn check(name: &str, status: &str, detail: impl Into<String>) -> Value {
    json!({
        "name": name,
        "status": status,
        "detail": bounded_detail(detail.into()),
    })
}

fn config_bool(config: &Value, key: &str, default: bool) -> bool {
    document::get_path(config, key)
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn acked_advisories(root: &Path) -> Vec<String> {
    let Ok(raw) = read_config(root) else {
        return Vec::new();
    };
    let Ok(config) = document::parse_document(&raw) else {
        return Vec::new();
    };
    document::get_path(&config, "security.acked_advisories")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn advisory_catalog() -> Vec<Value> {
    vec![json!({
        "id": "shai-hulud-2026-05",
        "title": "Mini Shai-Hulud worm — mistralai 2.4.6 compromised on PyPI",
        "severity": "critical",
        "published": "2026-05-12",
        "url": "https://socket.dev/blog/mini-shai-hulud-worm-pypi",
        "platforms": ["python"],
    })]
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SupplyComponent {
    name: String,
    version: String,
    ecosystem: String,
    source: String,
}

impl SupplyComponent {
    fn to_json(&self) -> Value {
        json!({
            "package": self.name,
            "version": self.version,
            "ecosystem": self.ecosystem,
            "source": self.source,
        })
    }
}

fn parse_requirements(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| REQUIREMENT_PIN_RE.captures(line))
        .filter_map(|captures| {
            Some((
                captures.get(1)?.as_str().to_owned(),
                captures.get(2)?.as_str().to_owned(),
            ))
        })
        .collect()
}

fn parse_pyproject(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines().take(4000) {
        if !line.contains("==") {
            continue;
        }
        for captures in QUOTED_PIN_RE.captures_iter(line) {
            if let (Some(name), Some(version)) = (captures.get(1), captures.get(2)) {
                out.push((name.as_str().to_owned(), version.as_str().to_owned()));
            }
        }
    }
    out
}

fn discover_plugin_components(root: &Path) -> Vec<SupplyComponent> {
    let mut out = Vec::new();
    let plugins = root.join("plugins");
    let Ok(entries) = fs::read_dir(&plugins) else {
        return out;
    };
    let mut directories: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect();
    directories.sort();
    for directory in directories.into_iter().take(128) {
        let plugin_name = directory
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("plugin")
            .to_owned();
        for (filename, parser) in [
            (
                "requirements.txt",
                parse_requirements as fn(&str) -> Vec<(String, String)>,
            ),
            ("requirements-dev.txt", parse_requirements),
            ("pyproject.toml", parse_pyproject),
        ] {
            let path = directory.join(filename);
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.file_type().is_file() || metadata.len() > 512 * 1024 {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for (name, version) in parser(&text) {
                out.push(SupplyComponent {
                    name,
                    version,
                    ecosystem: "PyPI".to_owned(),
                    source: format!("plugin:{plugin_name}"),
                });
            }
        }
    }
    out
}

fn extract_mcp_component(
    server_name: &str,
    command: &str,
    args: &[String],
) -> Option<SupplyComponent> {
    let command_lower = command.trim().to_ascii_lowercase();
    let launcher = if command_lower.ends_with("npx") {
        "npx"
    } else if command_lower.ends_with("uvx") {
        "uvx"
    } else {
        return None;
    };
    let reference = args.iter().find(|arg| !arg.starts_with('-'))?;
    if launcher == "npx" {
        let captures = NPX_PIN_RE.captures(reference)?;
        return Some(SupplyComponent {
            name: captures.get(1)?.as_str().to_owned(),
            version: captures.get(2)?.as_str().to_owned(),
            ecosystem: "npm".to_owned(),
            source: format!("mcp:{server_name}"),
        });
    }
    let captures = UVX_PIN_RE.captures(reference)?;
    Some(SupplyComponent {
        name: captures.get(1)?.as_str().to_owned(),
        version: captures.get(2)?.as_str().to_owned(),
        ecosystem: "PyPI".to_owned(),
        source: format!("mcp:{server_name}"),
    })
}

fn discover_mcp_components(root: &Path) -> Vec<SupplyComponent> {
    let Ok(raw) = read_config(root) else {
        return Vec::new();
    };
    let Ok(config) = document::merged_config(&raw) else {
        return Vec::new();
    };
    let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, value) in servers {
        let Some(server) = value.as_object() else {
            continue;
        };
        let command = server
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(args) = server.get("args").and_then(Value::as_array) else {
            continue;
        };
        let args: Vec<String> = args
            .iter()
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect();
        if let Some(component) = extract_mcp_component(name, command, &args) {
            out.push(component);
        }
    }
    out
}

fn supply_chain_components(root: &Path) -> Vec<SupplyComponent> {
    let mut components = discover_plugin_components(root);
    components.extend(discover_mcp_components(root));
    components.sort_by(|left, right| {
        left.source
            .cmp(&right.source)
            .then(left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then(left.version.cmp(&right.version))
    });
    components.truncate(MAX_SECURITY_COMPONENTS);
    components
}

fn vault_status_json(root: &Path) -> Value {
    match hermes_config::vault::VaultStore::new(root).status() {
        Ok(status) => json!({
            "initialized": status.initialized,
            "locked": status.locked,
            "healthy": status.healthy,
            "item_count": status.item_count,
            "key_present": status.key_present,
            "key_mode": status.key_mode,
            "keyref_present": status.keyref_present,
            "keyref_mode": status.keyref_mode,
            "error": status.error.as_deref().map(redact_text),
        }),
        Err(error) => json!({
            "initialized": false,
            "locked": false,
            "healthy": false,
            "item_count": null,
            "key_present": false,
            "key_mode": null,
            "error": redact_text(&error.to_string()),
        }),
    }
}

fn secret_sources_summary(config: &Value) -> Value {
    let mut enabled = Vec::new();
    if let Some(section) = config.get("secrets").and_then(Value::as_object) {
        for (name, value) in section {
            if value
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                enabled.push(name.clone());
            }
        }
    }
    enabled.sort();
    json!({
        "configured_count": enabled.len(),
        "enabled": enabled,
    })
}

fn trusted_dirs(root: &Path) -> Vec<String> {
    hermes_tools::skills_admin::trusted_project_dirs(root).unwrap_or_default()
}

fn hooks_count(config: &Value) -> usize {
    config
        .get("hooks")
        .and_then(Value::as_object)
        .map(|events| {
            events
                .values()
                .map(|value| value.as_array().map_or(0, Vec::len))
                .sum()
        })
        .unwrap_or(0)
}

fn egress_summary(root: &Path) -> Value {
    let payload = hermes_config::egress::status_payload(root);
    json!({
        "enabled": payload["enabled"],
        "configured": payload["configured"],
        "process_running": payload["process_running"],
        "listening": payload["listening"],
        "tunnel_port": payload["tunnel_port"],
        "next_step": payload["next_step"],
    })
}

fn security_status_payload(root: &Path) -> Value {
    let raw = read_config(root).unwrap_or_default();
    let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let components = supply_chain_components(root);
    let plugin_components = components
        .iter()
        .filter(|component| component.source.starts_with("plugin:"))
        .count();
    let mcp_components = components
        .iter()
        .filter(|component| component.source.starts_with("mcp:"))
        .count();
    let acked = acked_advisories(root);
    let blocklist_enabled = config_bool(&merged, "security.website_blocklist.enabled", false);
    let blocklist_domains = document::get_path(&merged, "security.website_blocklist.domains")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let egress = hermes_config::egress::status_payload(root);
    json!({
        "advisories": {
            "catalog": advisory_catalog(),
            "active": [],
            "acked": acked,
            "note": "The advisory catalog targets Python PyPI distributions; this standalone Rust binary installs none.",
        },
        "config": {
            "redact_secrets": config_bool(&merged, "security.redact_secrets", true),
            "redact_phone_numbers": config_bool(&merged, "security.redact_phone_numbers", true),
            "allow_private_urls": config_bool(&merged, "security.allow_private_urls", false),
            "website_blocklist_enabled": blocklist_enabled,
            "website_blocklist_domains": blocklist_domains,
            "protected_instruction_files": config_bool(
                &merged,
                "security.protected_instruction_files",
                true,
            ),
            "hooks_configured": hooks_count(&merged),
        },
        "secret_sources": secret_sources_summary(&merged),
        "vault": vault_status_json(root),
        "supply_chain": {
            "component_count": components.len(),
            "plugin_components": plugin_components,
            "mcp_components": mcp_components,
            "components": components.iter().map(SupplyComponent::to_json).collect::<Vec<_>>(),
            "network_scan": false,
            "note": "Local pinned-component inventory only; OSV.dev queries are not performed by the dashboard.",
        },
        "skills": {
            "trusted_project_dirs": trusted_dirs(root),
        },
        "egress": {
            "enabled": egress["enabled"],
            "configured": egress["configured"],
            "listening": egress["listening"],
        },
        "redacted": true,
    })
}

fn diagnostics_payload(root: &Path, profile: &str) -> Value {
    let mut checks = Vec::new();
    let raw_config = read_config(root);
    let (config_ok, config_version, latest_config_version) = match &raw_config {
        Ok(raw) => match document::parse_document(raw) {
            Ok(user) => {
                let version = document::get_path(&user, "_config_version")
                    .ok()
                    .flatten()
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let latest = document::get_path(document::defaults(), "_config_version")
                    .ok()
                    .flatten()
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let exists = root.join("config.yaml").is_file();
                if exists && document::merged_config_for_profile(root, raw).is_ok() {
                    checks.push(check("config", "ok", "config.yaml parses"));
                } else if exists {
                    checks.push(check("config", "error", "config.yaml could not be merged"));
                } else {
                    checks.push(check(
                        "config",
                        "warn",
                        "config.yaml is missing; bundled defaults apply",
                    ));
                }
                (true, version, latest)
            }
            Err(error) => {
                checks.push(check(
                    "config",
                    "error",
                    format!("config.yaml does not parse: {error}"),
                ));
                (false, 0, 0)
            }
        },
        Err(error) => {
            checks.push(check(
                "config",
                "error",
                format!("config.yaml unreadable: {error:#}"),
            ));
            (false, 0, 0)
        }
    };
    let latest_config_version = if latest_config_version == 0 {
        document::get_path(document::defaults(), "_config_version")
            .ok()
            .flatten()
            .and_then(Value::as_u64)
            .unwrap_or(0)
    } else {
        latest_config_version
    };

    let env_path = root.join(".env");
    let env_present =
        fs::symlink_metadata(&env_path).is_ok_and(|metadata| metadata.file_type().is_file());
    let env_key_count = fs::read_to_string(&env_path)
        .ok()
        .map(|text| hermes_config::credentials::parse_env_map(&text).len())
        .unwrap_or(0);
    checks.push(check(
        "env",
        "ok",
        format!(
            ".env {} ({} key name(s) visible)",
            if env_present { "present" } else { "absent" },
            env_key_count
        ),
    ));

    let (session_count, message_count) = match hermes_sqlite::session_stats(root) {
        Ok(stats) => {
            checks.push(check(
                "sessions",
                "ok",
                format!(
                    "{} session(s), {} message(s), {} bytes",
                    stats.sessions, stats.messages, stats.database_bytes
                ),
            ));
            (stats.sessions, stats.messages)
        }
        Err(error) => {
            checks.push(check(
                "sessions",
                "error",
                format!("session store unreadable: {error}"),
            ));
            (0, 0)
        }
    };

    let log_files = logs::inventory(root);
    let available_logs = log_files
        .iter()
        .filter(|row| row["available"] == json!(true))
        .count();
    checks.push(check(
        "logs",
        if available_logs > 0 { "ok" } else { "warn" },
        format!("{available_logs} log file(s) available"),
    ));

    let skill_count = match hermes_tools::skills_list::catalog_for_dashboard(root) {
        Ok(rows) => {
            checks.push(check(
                "skills",
                "ok",
                format!("{} skill row(s)", rows.len()),
            ));
            rows.len()
        }
        Err(error) => {
            checks.push(check(
                "skills",
                "error",
                format!("skills unreadable: {error:#}"),
            ));
            0
        }
    };

    let plugin_count = {
        let (manifests, diagnostics) = discover_plugins(root);
        let status = if diagnostics.is_empty() { "ok" } else { "warn" };
        checks.push(check(
            "plugins",
            status,
            format!(
                "{} plugin manifest(s), {} discovery diagnostic(s)",
                manifests.len(),
                diagnostics.len()
            ),
        ));
        manifests.len()
    };

    let memory_active = match raw_config.as_deref() {
        Ok(raw) => MemoryProviderConfig::parse(raw)
            .provider
            .clone()
            .unwrap_or_default(),
        Err(_) => String::new(),
    };
    let memory_rows = raw_config
        .as_deref()
        .map(|raw| provider_statuses(root, &MemoryProviderConfig::parse(raw)).len())
        .unwrap_or(0);
    checks.push(check(
        "memory",
        "ok",
        format!(
            "active provider: {}",
            if memory_active.is_empty() {
                "built-in"
            } else {
                &memory_active
            }
        ),
    ));

    let egress = hermes_config::egress::status_payload(root);
    let egress_enabled = egress["enabled"] == json!(true);
    let egress_configured = egress["configured"] == json!(true);
    let egress_listening = egress["listening"] == json!(true);
    let egress_status = if egress_enabled && (!egress_configured || !egress_listening) {
        "warn"
    } else {
        "ok"
    };
    checks.push(check(
        "egress",
        egress_status,
        format!(
            "enabled={}, configured={}, listening={}",
            egress_enabled, egress_configured, egress_listening
        ),
    ));

    let security = security_status_payload(root);
    let vault_healthy = security["vault"]["healthy"] != json!(false)
        || security["vault"]["initialized"] == json!(false);
    checks.push(check(
        "security",
        if vault_healthy { "ok" } else { "warn" },
        format!(
            "{} local supply-chain component(s), redact_secrets={}",
            security["supply_chain"]["component_count"], security["config"]["redact_secrets"]
        ),
    ));

    let has_error = checks.iter().any(|row| row["status"] == json!("error"));
    let has_warn = checks.iter().any(|row| row["status"] == json!("warn"));
    let overall = if has_error || has_warn {
        "degraded"
    } else {
        "ok"
    };
    json!({
        "ok": !has_error,
        "status": overall,
        "profile": profile,
        "version": super::VERSION,
        "checks": checks,
        "counts": {
            "sessions": session_count,
            "messages": message_count,
            "skills": skill_count,
            "plugins": plugin_count,
            "memory_providers": memory_rows,
            "logs": available_logs,
        },
        "config_version": config_version,
        "latest_config_version": latest_config_version,
        "config_parse_ok": config_ok,
        "redacted": true,
    })
}

/// `GET /api/ops/health` — authenticated diagnostics summary.
pub(super) async fn health(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let profile = scope.name;
    match tokio::task::spawn_blocking(move || diagnostics_payload(&root, &profile)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to collect diagnostics",
        ),
    }
}

fn doctor_result(root: &Path, profile: &str) -> (i32, Vec<String>) {
    let payload = diagnostics_payload(root, profile);
    let mut lines = vec![
        "Hermes Doctor (bounded local diagnostics)".to_owned(),
        format!(
            "Profile: {profile} | Version: {} | Status: {}",
            payload["version"].as_str().unwrap_or("unknown"),
            payload["status"].as_str().unwrap_or("degraded")
        ),
        String::new(),
    ];
    for row in payload["checks"].as_array().into_iter().flatten() {
        let prefix = match row["status"].as_str() {
            Some("ok") => "✓",
            Some("warn") => "⚠",
            _ => "✗",
        };
        let name = row["name"].as_str().unwrap_or("check");
        let detail = row["detail"].as_str().unwrap_or("");
        lines.push(format!("{prefix} {name}: {detail}"));
    }
    lines.push(String::new());
    let exit = if payload["config_parse_ok"] == json!(true) {
        0
    } else {
        1
    };
    lines.push(format!(
        "Result: {}",
        if exit == 0 {
            "all blocking checks passed"
        } else {
            "blocking check failed"
        }
    ));
    (exit, lines)
}

fn config_migrate_result(root: &Path) -> (i32, Vec<String>) {
    let latest = document::get_path(document::defaults(), "_config_version")
        .ok()
        .flatten()
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let raw = read_config(root);
    let (current, parse_error) = match &raw {
        Ok(source) => match document::parse_document(source) {
            Ok(user) => (
                document::get_path(&user, "_config_version")
                    .ok()
                    .flatten()
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                None,
            ),
            Err(error) => (0, Some(error.to_string())),
        },
        Err(error) => (0, Some(format!("{error:#}"))),
    };
    let mut lines = vec![
        "Config migration plan (read-only)".to_owned(),
        format!("config_version: {current}"),
        format!("latest_config_version: {latest}"),
    ];
    let exit = if let Some(error) = parse_error {
        lines.push(format!("config.yaml parse error: {}", redact_text(&error)));
        lines.push("No files were modified.".to_owned());
        1
    } else if current == latest {
        lines.push("Config is up to date; no migration needed.".to_owned());
        0
    } else {
        lines.push(
            "A config migration is available, but dashboard migration writes are not ported; run `hermes config migrate` from the CLI."
                .to_owned(),
        );
        0
    };
    (exit, lines)
}

fn prompt_size_result(root: &Path) -> (i32, Vec<String>) {
    let raw = read_config(root).unwrap_or_default();
    let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let skill_rows = hermes_tools::skills_list::catalog_for_dashboard(root).unwrap_or_default();
    let mut skill_bytes: u64 = 0;
    let mut scanned = 0usize;
    let skills_dir = root.join("skills");
    if let Ok(entries) = fs::read_dir(&skills_dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_dir()
                    && !path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .collect();
        paths.sort();
        for directory in paths {
            if scanned >= MAX_SKILL_SCAN_FILES {
                break;
            }
            let skill_md = directory.join("SKILL.md");
            if let Ok(metadata) = fs::symlink_metadata(&skill_md)
                && metadata.file_type().is_file()
            {
                skill_bytes = skill_bytes.saturating_add(metadata.len());
                scanned += 1;
            }
        }
    }
    let mcp_servers = merged
        .get("mcp_servers")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    let tool_count = hermes_tools::registry::ALL.len();
    let toolsets = document::get_path(&merged, "platform_toolsets.cli")
        .ok()
        .flatten()
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let estimate = 2048u64
        .saturating_add(skill_bytes)
        .saturating_add((tool_count as u64) * 512)
        .saturating_add((mcp_servers as u64) * 256);
    let lines = vec![
        "Hermes prompt size (bounded local estimate)".to_owned(),
        format!("Registered tools: {tool_count}"),
        format!("Configured CLI toolsets: {toolsets}"),
        format!("MCP servers: {mcp_servers}"),
        format!("Skills: {} scanned, {} bytes", skill_rows.len(), skill_bytes),
        format!("Approximate prompt bytes: ~{estimate}"),
        "Note: approximation only; live tokenizer/prompt assembly is not executed by the dashboard."
            .to_owned(),
    ];
    (0, lines)
}

fn flattened_key_paths(value: &Value, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth > 4 || out.len() >= MAX_DEBUG_KEYS {
        return;
    }
    let Some(object) = value.as_object() else {
        return;
    };
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort();
    for key in keys {
        if out.len() >= MAX_DEBUG_KEYS {
            break;
        }
        if key.starts_with('_') && prefix.is_empty() {
            continue;
        }
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        out.push(path.clone());
        if let Some(child) = object.get(key)
            && child.is_object()
        {
            flattened_key_paths(child, &path, depth + 1, out);
        }
    }
}

fn env_key_names(root: &Path) -> Vec<String> {
    let env = ProfileEnv::load(root);
    let mut names = BTreeSet::new();
    if let Some(catalog) = document::optional_env().as_object() {
        for name in catalog.keys() {
            if env
                .resolve(name, |variable| std::env::var(variable).ok())
                .is_some_and(|value| !value.is_empty())
            {
                names.insert(name.clone());
            }
        }
    }
    if let Ok(text) = fs::read_to_string(root.join(".env")) {
        for (name, value) in hermes_config::credentials::parse_env_map(&text) {
            if !value.is_empty() {
                names.insert(name);
            }
        }
    }
    names.into_iter().take(MAX_DEBUG_ENV_KEYS).collect()
}

fn debug_info_payload(root: &Path, profile: &str) -> Value {
    let raw = read_config(root).unwrap_or_default();
    let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let mut config_keys = Vec::new();
    flattened_key_paths(&parsed, "", 0, &mut config_keys);
    let merged = document::merged_config(&raw).unwrap_or_else(|_| json!({}));
    let model = document::get_path(&merged, "model.default")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .unwrap_or("(not set)");
    let provider = document::get_path(&merged, "model.provider")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or("(auto)");
    let terminals = document::get_path(&merged, "terminal.backend")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .unwrap_or("local");
    let plugins: Vec<Value> = discover_plugins(root)
        .0
        .iter()
        .take(64)
        .map(|manifest| {
            json!({
                "name": manifest.name,
                "key": manifest.key,
                "version": manifest.version,
                "source": manifest.source,
            })
        })
        .collect();
    let (enabled, disabled) = enabled_selection(&merged);
    let log_rows: Vec<Value> = logs::inventory(root)
        .into_iter()
        .map(|row| {
            json!({
                "name": row["name"],
                "filename": row["filename"],
                "available": row["available"],
                "size": row["size"],
                "rotated": row["rotated"],
            })
        })
        .collect();
    let memory_rows: Vec<Value> = provider_statuses(root, &MemoryProviderConfig::parse(&raw))
        .iter()
        .map(|row| {
            json!({
                "name": row.name,
                "status": row.status,
                "configured": row.configured,
                "missing_env": row.missing_env,
            })
        })
        .collect();
    let security = security_status_payload(root);
    let info = json!({
        "version": super::VERSION,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "profile": profile,
        "profile_root": root.display().to_string(),
        "model": redact_text(model),
        "provider": redact_text(provider),
        "terminal_backend": terminals,
        "config_keys": config_keys,
        "env_keys_present": env_key_names(root),
        "plugins": plugins,
        "plugins_enabled": enabled,
        "plugins_disabled": disabled,
        "memory": memory_rows,
        "logs": log_rows,
        "security": {
            "acked_advisories": security["advisories"]["acked"],
            "vault": security["vault"],
            "supply_chain_components": security["supply_chain"]["component_count"],
            "website_blocklist_enabled": security["config"]["website_blocklist_enabled"],
        },
        "egress": egress_summary(root),
    });
    let mut lines = vec![
        "--- hermes debug info ---".to_owned(),
        format!("version: {}", info["version"].as_str().unwrap_or("unknown")),
        format!(
            "os: {} {}",
            info["os"].as_str().unwrap_or("unknown"),
            info["arch"].as_str().unwrap_or("unknown")
        ),
        format!("profile: {profile}"),
        format!("profile_root: {}", root.display()),
        format!(
            "config_keys: {}",
            info["config_keys"]
                .as_array()
                .map(|keys| keys
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        format!(
            "env_keys_present: {}",
            info["env_keys_present"]
                .as_array()
                .map(|keys| keys
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        format!(
            "plugins: {}",
            info["plugins"]
                .as_array()
                .map(|rows| rows
                    .iter()
                    .filter_map(|row| row["name"].as_str())
                    .collect::<Vec<_>>()
                    .join(", "))
                .unwrap_or_default()
        ),
        format!(
            "logs: {}",
            log_rows
                .iter()
                .filter(|row| row["available"] == json!(true))
                .filter_map(|row| row["filename"].as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "--- end debug info ---".to_owned(),
    ];
    lines = lines.into_iter().map(|line| redact_text(&line)).collect();
    json!({
        "info": info,
        "text": lines.join("\n"),
        "redacted": true,
    })
}

/// `GET /api/ops/debug-info`.
pub(super) async fn debug_info(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let profile = scope.name;
    match tokio::task::spawn_blocking(move || debug_info_payload(&root, &profile)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to collect debug info",
        ),
    }
}

#[derive(serde::Deserialize, Default)]
struct DebugShareRequest {
    consent: Option<bool>,
    #[serde(default)]
    lines: Option<usize>,
    #[serde(default)]
    redact: Option<bool>,
}

/// `POST /api/ops/debug-share` — consent-gated; paste upload itself is an explicit gap.
pub(super) async fn debug_share(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Response {
    let request: DebugShareRequest = if body.is_empty() {
        DebugShareRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let consent = request.consent.unwrap_or(false);
    audit::log(
        &state.profile_root,
        "debug_share",
        &[
            ("user_id", json!(principal.identity.user_id)),
            ("consent", json!(consent)),
            (
                "result",
                json!(if consent {
                    "upload_unavailable"
                } else {
                    "consent_required"
                }),
            ),
        ],
    );
    if !consent {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Debug share requires explicit consent (consent: true)",
        );
    }
    let _ = (request.lines, request.redact);
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        "Debug paste upload is not supported in this build; use GET /api/ops/debug-info for a redacted local snapshot.",
    )
}

/// `GET /api/security/status`.
pub(super) async fn security_status(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || security_status_payload(&root)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to collect security status",
        ),
    }
}

/// `GET /api/egress/status`.
pub(super) async fn egress_status(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || hermes_config::egress::status_payload(&root)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to collect egress status",
        ),
    }
}

fn checkpoints_payload(root: &Path) -> Value {
    let checkpoint_dir = root.join("checkpoints");
    let mut sessions = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut total_files: usize = 0;
    if let Ok(entries) = fs::read_dir(&checkpoint_dir) {
        let mut directories: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect();
        directories.sort();
        for directory in directories.into_iter().take(MAX_CHECKPOINT_SESSIONS) {
            let mut files = 0usize;
            let mut bytes = 0u64;
            walk_checkpoint_dir(&directory, 0, &mut files, &mut bytes, &mut total_files);
            total_bytes = total_bytes.saturating_add(bytes);
            sessions.push(json!({
                "session": directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("unknown"),
                "files": files,
                "bytes": bytes,
            }));
        }
    }
    let footprint_notice = fs::read_to_string(root.join("config.yaml"))
        .ok()
        .and_then(|source| {
            hermes_tools::checkpoints::checkpoint_footprint_notice_from_config(root, &source)
        });
    json!({
        "sessions": sessions,
        "total_bytes": total_bytes,
        "total_files": total_files,
        "bounded": true,
        "footprint_notice": footprint_notice,
    })
}

fn walk_checkpoint_dir(
    directory: &Path,
    depth: usize,
    files: &mut usize,
    bytes: &mut u64,
    total_files: &mut usize,
) {
    if depth > 16 || *total_files >= MAX_CHECKPOINT_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if *total_files >= MAX_CHECKPOINT_FILES {
            return;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.file_type().is_dir() {
            walk_checkpoint_dir(&path, depth + 1, files, bytes, total_files);
        } else if metadata.file_type().is_file() {
            *files += 1;
            *bytes = bytes.saturating_add(metadata.len());
            *total_files += 1;
        }
    }
}

/// `GET /api/ops/checkpoints` — read-only checkpoint shadow-store inventory.
pub(super) async fn checkpoints(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || checkpoints_payload(&root)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to inspect checkpoints",
        ),
    }
}

async fn execute_action<F>(
    state: GatewayState,
    principal: Principal,
    root: PathBuf,
    name: &'static str,
    work: F,
) -> Response
where
    F: FnOnce(&Path) -> (i32, Vec<String>) + Send + 'static,
{
    let audit_root = root.clone();
    state.dashboard.actions().begin(name);
    let result = tokio::task::spawn_blocking(move || work(&root)).await;
    let (exit_code, lines) = match result {
        Ok(outcome) => outcome,
        Err(_) => (1, vec!["Action worker failed".to_owned()]),
    };
    state.dashboard.actions().finish(name, exit_code, &lines);
    audit::log(
        &audit_root,
        "ops_action",
        &[
            ("name", json!(name)),
            ("exit_code", json!(exit_code)),
            ("user_id", json!(principal.identity.user_id)),
            ("provider", json!(principal.provider)),
        ],
    );
    Json(json!({
        "ok": true,
        "name": name,
        "pid": null,
        "running": false,
        "exit_code": exit_code,
        "status": "completed",
        "status_url": format!("/api/actions/{name}/status"),
    }))
    .into_response()
}

/// `POST /api/ops/doctor`.
pub(super) async fn run_doctor(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let profile = scope.name;
    execute_action(state, principal, scope.root, "doctor", move |root| {
        doctor_result(root, &profile)
    })
    .await
}

/// `POST /api/ops/security-audit`.
pub(super) async fn run_security_audit(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    execute_action(state, principal, root, "security-audit", |root| {
        let payload = security_status_payload(root);
        let active = payload["advisories"]["active"]
            .as_array()
            .map_or(0, Vec::len);
        let acked = payload["advisories"]["acked"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let mut lines = vec![
            "Hermes security audit (local inventory)".to_owned(),
            format!("Active advisories: {active}"),
            format!(
                "Acknowledged advisories: {}",
                if acked.is_empty() { "none" } else { &acked }
            ),
            format!(
                "Vault: initialized={}, healthy={}, items={}",
                payload["vault"]["initialized"],
                payload["vault"]["healthy"],
                payload["vault"]["item_count"]
            ),
            format!(
                "Config: redact_secrets={}, allow_private_urls={}, website_blocklist={} ({} domain(s)), hooks={}",
                payload["config"]["redact_secrets"],
                payload["config"]["allow_private_urls"],
                payload["config"]["website_blocklist_enabled"],
                payload["config"]["website_blocklist_domains"],
                payload["config"]["hooks_configured"]
            ),
            format!(
                "Supply-chain components: {} (plugin={}, mcp={})",
                payload["supply_chain"]["component_count"],
                payload["supply_chain"]["plugin_components"],
                payload["supply_chain"]["mcp_components"]
            ),
        ];
        if let Some(components) = payload["supply_chain"]["components"].as_array() {
            for component in components.iter().take(100) {
                lines.push(format!(
                    "  {}=={} [{}] ({})",
                    component["package"].as_str().unwrap_or("?"),
                    component["version"].as_str().unwrap_or("?"),
                    component["ecosystem"].as_str().unwrap_or("?"),
                    component["source"].as_str().unwrap_or("?")
                ));
            }
        }
        lines.push(
            "No OSV.dev network scan was performed; this is the bounded local inventory."
                .to_owned(),
        );
        (0, lines)
    })
    .await
}

/// `POST /api/ops/prompt-size`.
pub(super) async fn run_prompt_size(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    execute_action(state, principal, root, "prompt-size", prompt_size_result).await
}

/// `POST /api/ops/dump`.
pub(super) async fn run_dump(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let scope = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let profile = scope.name;
    execute_action(state, principal, scope.root, "dump", move |root| {
        let payload = debug_info_payload(root, &profile);
        let text = payload["text"].as_str().unwrap_or_default();
        (0, text.lines().map(str::to_owned).collect())
    })
    .await
}

/// `POST /api/ops/config-migrate`.
pub(super) async fn run_config_migrate(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
) -> Response {
    let root = match super::scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    execute_action(
        state,
        principal,
        root,
        "config-migrate",
        config_migrate_result,
    )
    .await
}

/// Dashboard router fragment for ops, security, egress, debug and action status routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/ops/health", get(health))
        .route("/api/ops/doctor", post(run_doctor))
        .route("/api/ops/security-audit", post(run_security_audit))
        .route("/api/ops/prompt-size", post(run_prompt_size))
        .route("/api/ops/dump", post(run_dump))
        .route("/api/ops/config-migrate", post(run_config_migrate))
        .route("/api/ops/checkpoints", get(checkpoints))
        .route("/api/ops/debug-info", get(debug_info))
        .route("/api/ops/debug-share", post(debug_share))
        .route("/api/security/status", get(security_status))
        .route("/api/egress/status", get(egress_status))
        .route(
            "/api/actions/{name}/status",
            get(super::actions::status_route),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn security_component_discovery_finds_plugin_and_mcp_pins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let plugin = root.join("plugins/demo");
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("requirements.txt"),
            "requests==2.32.3\nloose>=1.0\n",
        )
        .unwrap();
        fs::write(
            root.join("config.yaml"),
            "mcp_servers:\n  tools:\n    command: npx\n    args: [\"-y\", \"@scope/pkg@1.2.3\"]\n  bytes:\n    command: uvx\n    args: [\"mcp==0.9.0\"]\n",
        )
        .unwrap();
        let components = supply_chain_components(root);
        assert!(components.iter().any(|component| {
            component.source == "plugin:demo"
                && component.name == "requests"
                && component.version == "2.32.3"
        }));
        assert!(components.iter().any(|component| {
            component.source == "mcp:tools"
                && component.name == "@scope/pkg"
                && component.ecosystem == "npm"
        }));
        assert!(components.iter().any(|component| {
            component.source == "mcp:bytes"
                && component.name == "mcp"
                && component.ecosystem == "PyPI"
        }));
    }

    #[test]
    fn debug_info_lists_key_names_without_secret_values() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("tester");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.yaml"),
            "model:\n  default: test-model\nproviders:\n  box:\n    api_key: sk-literal-secret-value\n",
        )
        .unwrap();
        fs::write(root.join(".env"), "CUSTOM_SECRET=super-secret-env-value\n").unwrap();
        let payload = debug_info_payload(&root, "tester");
        let text = payload.to_string();
        assert!(text.contains("providers.box.api_key"), "{text}");
        assert!(text.contains("CUSTOM_SECRET"), "{text}");
        assert!(!text.contains("sk-literal-secret-value"), "{text}");
        assert!(!text.contains("super-secret-env-value"), "{text}");
    }

    #[test]
    fn checkpoint_inventory_is_bounded_and_sums_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let session = root.join("checkpoints/sess-1");
        fs::create_dir_all(session.join("nested")).unwrap();
        fs::write(session.join("a.json"), "12345").unwrap();
        fs::write(session.join("nested/b.json"), "123").unwrap();
        let payload = checkpoints_payload(root);
        assert_eq!(payload["sessions"][0]["session"], json!("sess-1"));
        assert_eq!(payload["sessions"][0]["files"], json!(2));
        assert_eq!(payload["sessions"][0]["bytes"], json!(8));
        assert_eq!(payload["total_bytes"], json!(8));
    }

    #[test]
    fn known_actions_match_ops_routes() {
        assert_eq!(
            super::super::actions::KNOWN_ACTIONS,
            [
                "doctor",
                "security-audit",
                "prompt-size",
                "dump",
                "config-migrate",
                "computer-use-grant"
            ]
        );
    }
}
