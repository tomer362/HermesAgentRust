//! `hermes plugins validate` — admission checks for a plugin directory.
//!
//! Extends the existing static manifest checks with manifest_version/python_runtime gates,
//! python dependency declaration checks, update_url trust, platforms, requires_plugins,
//! provides_tools/provides_hooks shape + built-in collisions, and the bounded plugin scan.
//! Python capability probing remains a recorded gap (the port does not execute plugin code here).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::Result;
use hermes_config::document as doc;
use serde_json::Value;

use crate::plugin_audit::{core_override_findings, private_import_warnings};
use crate::plugin_download::https_update_url;
use crate::plugin_probe::run_capability_probe_in_home;
use crate::plugin_scan::{format_scan_report, scan_plugin};

pub(crate) const HOOKS: [&str; 37] = [
    "pre_tool_call",
    "post_tool_call",
    "transform_terminal_output",
    "transform_tool_result",
    "transform_llm_output",
    "pre_llm_call",
    "post_llm_call",
    "on_stream_start",
    "on_stream_delta",
    "on_stream_end",
    "on_interim_message",
    "pre_verify",
    "pre_api_request",
    "post_api_request",
    "api_request_error",
    "pre_auxiliary_call",
    "post_auxiliary_call",
    "transform_api_error_classification",
    "on_session_start",
    "on_session_end",
    "on_session_finalize",
    "on_session_reset",
    "on_session_delete",
    "on_session_open",
    "on_skill_lifecycle",
    "subagent_start",
    "subagent_stop",
    "pre_gateway_dispatch",
    "post_gateway_admission",
    "agent_loop_stopped",
    "pre_approval_request",
    "post_approval_response",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_room_member_activity",
];

#[derive(Clone, Debug, Default)]
pub(crate) struct ValidationReport {
    pub checks: Vec<(String, bool, String)>,
    pub warnings: Vec<String>,
    /// Plugin-host readiness; informational, never fails admission.
    pub isolation: Option<hermes_tools::plugins::IsolationReport>,
}

impl ValidationReport {
    pub(crate) fn ok(&self) -> bool {
        self.checks.iter().all(|(_, ok, _)| *ok)
    }

    fn add(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.checks.push((name.to_owned(), ok, detail.into()));
    }
}

fn upper_snake(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

fn version_spec_valid(spec: &str) -> bool {
    for clause in spec.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let target = clause.trim_start_matches(['<', '>', '=', '!']).trim();
        let target = target.trim_start_matches(['v', 'V']);
        if target.is_empty()
            || !target
                .split('.')
                .all(|segment| !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit()))
        {
            return false;
        }
    }
    true
}

fn manifest_file(dir: &Path) -> Option<std::path::PathBuf> {
    ["plugin.yaml", "plugin.yml"]
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
        .or_else(|| {
            let portable = dir.join("plugin.json");
            portable.is_file().then_some(portable)
        })
}

fn check_manifest(manifest: &Value, dir: &Path, report: &mut ValidationReport, probe: bool) {
    let missing = ["name", "version", "description"]
        .iter()
        .filter(|field| match manifest.get(*field) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        })
        .map(|field| (*field).to_owned())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        report.add(
            "manifest fields",
            true,
            "name, version, description present",
        );
    } else {
        report.add(
            "manifest fields",
            false,
            format!("missing required field(s): {}", missing.join(", ")),
        );
    }
    let requires = manifest
        .get("requires_hermes")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if requires.is_empty() {
        report.add("requires_hermes", true, "not declared");
    } else if version_spec_valid(requires) {
        report.add("requires_hermes", true, format!("spec '{requires}' parses"));
    } else {
        report.add(
            "requires_hermes",
            false,
            format!("requires_hermes spec '{requires}' does not parse"),
        );
    }
    match manifest.get("manifest_version") {
        None | Some(Value::Null) => report.add("manifest_version", true, "defaults to 1"),
        Some(value) if value.as_i64().is_some() => {
            let version = value.as_i64().unwrap_or(1);
            if version >= 1 {
                if version > 2 {
                    report.warnings.push(format!(
                        "manifest_version {version} is newer than supported (2); unknown fields are ignored"
                    ));
                }
                report.add(
                    "manifest_version",
                    true,
                    format!("version {version} recognized"),
                );
            } else {
                report.add(
                    "manifest_version",
                    false,
                    "manifest_version must be a positive integer",
                );
            }
        }
        Some(_) => report.add(
            "manifest_version",
            false,
            "manifest_version must be an integer",
        ),
    }
    let python_runtime = manifest
        .get("python_runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if python_runtime.is_empty() || python_runtime.eq_ignore_ascii_case("external") {
        report.add(
            "python_runtime",
            true,
            if python_runtime.is_empty() {
                "default runtime"
            } else {
                "external sidecar"
            },
        );
    } else {
        report.add(
            "python_runtime",
            false,
            format!("unknown python_runtime '{python_runtime}' (expected 'external' or absent)"),
        );
    }
    match manifest.get("config_schema") {
        None | Some(Value::Null) => report.add("config schema", true, "not declared"),
        Some(Value::Object(schema)) if schema.is_empty() => {
            report.add("config schema", true, "not declared")
        }
        Some(Value::Object(schema)) => {
            let mut problems = Vec::new();
            for (key, spec) in schema {
                let Some(spec) = spec.as_object() else {
                    problems.push(format!("config_schema.{key}: must be a mapping"));
                    continue;
                };
                if let Some(kind) = spec.get("type").and_then(Value::as_str)
                    && !matches!(
                        kind.to_lowercase().as_str(),
                        "str"
                            | "string"
                            | "int"
                            | "integer"
                            | "float"
                            | "number"
                            | "bool"
                            | "boolean"
                            | "list"
                            | "array"
                            | "dict"
                            | "object"
                            | "secret"
                    )
                {
                    problems.push(format!("config_schema.{key}: unknown type '{kind}'"));
                }
                if spec
                    .get("required")
                    .is_some_and(|value| !value.is_boolean())
                {
                    problems.push(format!("config_schema.{key}: required must be a boolean"));
                }
            }
            if problems.is_empty() {
                report.add("config schema", true, "shape valid");
            } else {
                report.add("config schema", false, problems.join("; "));
            }
        }
        Some(_) => report.add(
            "config schema",
            false,
            "config_schema: must be a mapping of key -> spec",
        ),
    }
    let mut env_problems = Vec::new();
    match manifest.get("requires_env") {
        None | Some(Value::Null) => {}
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                let name = match entry {
                    Value::String(name) => name.trim(),
                    Value::Object(spec) => spec
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim(),
                    _ => {
                        env_problems.push(format!(
                            "requires_env[{index}]: must be a string or mapping"
                        ));
                        continue;
                    }
                };
                if !upper_snake(name) {
                    env_problems.push(format!(
                        "requires_env[{index}]: '{name}' is not UPPER_SNAKE_CASE"
                    ));
                }
            }
        }
        Some(_) => env_problems.push("requires_env: must be a list".to_owned()),
    }
    if env_problems.is_empty() {
        report.add("requires_env", true, "all entries UPPER_SNAKE");
    } else {
        report.add("requires_env", false, env_problems.join("; "));
    }
    let mut capability_problems = Vec::new();
    match manifest.get("capabilities") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(capability) = item.as_str().map(str::trim) else {
                    capability_problems.push("capabilities: entries must be strings".to_owned());
                    continue;
                };
                if crate::plugins_cmd::capability_legacy_path(capability).is_none() {
                    capability_problems
                        .push(format!("capabilities: unknown capability '{capability}'"));
                }
            }
        }
        Some(_) => capability_problems.push("capabilities: must be a list".to_owned()),
    }
    if capability_problems.is_empty() {
        report.add("capabilities", true, "declarations valid");
    } else {
        report.add("capabilities", false, capability_problems.join("; "));
    }
    // update_url trust gate
    match manifest.get("update_url") {
        None | Some(Value::Null) => {}
        Some(Value::String(url)) if url.trim().is_empty() => {}
        Some(Value::String(url)) => match https_update_url(url) {
            Ok(_) => report.add("update_url", true, "https URL"),
            Err(error) => report.add("update_url", false, error),
        },
        Some(_) => report.add("update_url", false, "update_url must be a string"),
    }
    // platforms
    match manifest.get("platforms") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items))
            if items
                .iter()
                .all(|item| item.as_str().is_some_and(|text| !text.trim().is_empty())) =>
        {
            report.add("platforms", true, "valid")
        }
        Some(Value::Array(_)) => report.add(
            "platforms",
            false,
            "platforms entries must be non-empty strings",
        ),
        Some(_) => report.add("platforms", false, "platforms must be a list"),
    }
    // requires_plugins
    match manifest.get("requires_plugins") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            let mut problems = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let Some(map) = item.as_object() else {
                    problems.push(format!("requires_plugins[{index}]: must be a mapping"));
                    continue;
                };
                if map
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    problems.push(format!("requires_plugins[{index}]: missing plugin id"));
                }
                if map
                    .get("version_range")
                    .is_some_and(|value| !value.is_string())
                {
                    problems.push(format!(
                        "requires_plugins[{index}]: version_range must be a string"
                    ));
                }
            }
            if problems.is_empty() {
                report.add("requires_plugins", true, "shape valid");
            } else {
                report.add("requires_plugins", false, problems.join("; "));
            }
        }
        Some(_) => report.add("requires_plugins", false, "requires_plugins must be a list"),
    }
    // python_dependencies
    let mut dependency_problems = Vec::new();
    match manifest.get("python_dependencies") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                let Some(spec) = item.as_str().map(str::trim).filter(|spec| !spec.is_empty())
                else {
                    dependency_problems.push(format!(
                        "python_dependencies[{index}]: must be a non-empty string"
                    ));
                    continue;
                };
                if spec.contains('\n') || spec.chars().any(char::is_control) {
                    dependency_problems.push(format!(
                        "python_dependencies[{index}]: contains control characters"
                    ));
                }
            }
        }
        Some(_) => dependency_problems.push("python_dependencies: must be a list".to_owned()),
    }
    let pyproject = dir.join("pyproject.toml");
    if let Ok(text) = fs::read_to_string(&pyproject) {
        let mut open_brackets = 0i32;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && !trimmed.contains(']') {
                dependency_problems.push("pyproject.toml: unclosed table header".to_owned());
                break;
            }
            for ch in trimmed.chars() {
                if ch == '[' {
                    open_brackets += 1;
                } else if ch == ']' {
                    open_brackets -= 1;
                }
            }
            if open_brackets < 0 {
                dependency_problems.push("pyproject.toml: unbalanced brackets".to_owned());
                break;
            }
        }
        if open_brackets != 0 && dependency_problems.is_empty() {
            dependency_problems.push("pyproject.toml: unbalanced brackets".to_owned());
        }
    }
    if dependency_problems.is_empty() {
        report.add("python dependencies", true, "declarations valid");
    } else {
        report.add("python dependencies", false, dependency_problems.join("; "));
    }
    // provides_tools / built-in collisions
    let mut tool_problems = Vec::new();
    match manifest.get("provides_tools") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            let mut collisions = Vec::new();
            let platform_name = manifest
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|kind| kind == "platform")
                .then(|| {
                    manifest
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase()
                });
            for item in items {
                let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty())
                else {
                    tool_problems.push("provides_tools entries must be strings".to_owned());
                    continue;
                };
                let bundled_platform_handover = platform_name.as_ref().is_some_and(|plugin| {
                    !plugin.is_empty()
                        && (name.eq_ignore_ascii_case(plugin)
                            || name.to_ascii_lowercase().starts_with(&format!("{plugin}_")))
                });
                if hermes_tools::plugins::is_builtin_tool_name(name) && !bundled_platform_handover {
                    collisions.push(name.to_owned());
                }
            }
            if !collisions.is_empty() {
                tool_problems.push(format!(
                    "tool name(s) collide with built-in tools: {}",
                    collisions.join(", ")
                ));
            }
        }
        Some(_) => tool_problems.push("provides_tools must be a list".to_owned()),
    }
    if tool_problems.is_empty() {
        report.add("provides_tools", true, "declarations valid");
    } else {
        report.add("provides_tools", false, tool_problems.join("; "));
    }
    let mut hook_problems = Vec::new();
    match manifest.get("provides_hooks") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty())
                else {
                    hook_problems.push("provides_hooks entries must be strings".to_owned());
                    continue;
                };
                if !HOOKS.contains(&name) {
                    hook_problems.push(format!("unknown hook '{name}'"));
                }
            }
        }
        Some(_) => hook_problems.push("provides_hooks must be a list".to_owned()),
    }
    if hook_problems.is_empty() {
        report.add("provides_hooks", true, "declarations valid");
    } else {
        report.add("provides_hooks", false, hook_problems.join("; "));
    }
    // loadable entries
    let mut loadable = Vec::new();
    for entry in ["__init__.py", "desktop/plugin.js", "plugin.json"] {
        if dir.join(entry).is_file() {
            loadable.push(entry);
        }
    }
    if manifest.get("provides_locales").and_then(Value::as_bool) == Some(true)
        && dir.join("locales").is_dir()
    {
        loadable.push("locales/ (language pack)");
    }
    if loadable.is_empty() {
        report.add(
            "loadable",
            false,
            "nothing to load: no __init__.py, desktop/plugin.js, plugin.json or provides_locales + locales/ beside plugin.yaml",
        );
    } else {
        report.add("loadable", true, format!("entry: {}", loadable.join(", ")));
    }
    let scan = scan_plugin(dir);
    if scan.is_dangerous() {
        report.add("security scan", false, format_scan_report(&scan));
    } else {
        report.add("security scan", true, scan.verdict.clone());
        if scan.verdict == "caution" {
            report.warnings.push(format!(
                "security scan caution: {}",
                scan.findings
                    .iter()
                    .map(|finding| format!(
                        "{} ({}:{})",
                        finding.pattern_id, finding.file, finding.line
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let kind = manifest
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("standalone");
    let init_file = dir.join("__init__.py");
    if !probe {
        // Doctor runs the capability probe itself against its staged copy.
    } else if !init_file.is_file() {
        report
            .warnings
            .push("no __init__.py — capability probe skipped (manifest-only plugin)".to_owned());
        report.add("capability probe", true, "skipped (no __init__.py)");
    } else {
        let init_text = fs::read_to_string(&init_file).unwrap_or_default();
        if init_text.trim().is_empty() {
            report.add("capability probe", true, "skipped (empty __init__.py)");
        } else {
            match run_capability_probe_in_home(dir, kind, manifest, None, None) {
                Err(error) => report.add("capability probe", false, error),
                Ok(recorded) => {
                    if recorded.providers.is_empty() {
                        report.add("capability probe", true, "register() ran in isolation");
                    } else {
                        report.add(
                            "capability probe",
                            true,
                            format!(
                                "import registered provider(s): {}",
                                recorded.providers.join(", ")
                            ),
                        );
                    }
                    for (kind_name, manifest_key, actual) in [
                        ("tools", "provides_tools", &recorded.tools),
                        ("hooks", "provides_hooks", &recorded.hooks),
                        ("middleware", "provides_middleware", &recorded.middleware),
                    ] {
                        let declared: BTreeSet<String> = manifest
                            .get(manifest_key)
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
                            .unwrap_or_default();
                        let actual_set: BTreeSet<String> = actual.iter().cloned().collect();
                        let undeclared: Vec<String> =
                            actual_set.difference(&declared).cloned().collect();
                        let mut unregistered: Vec<String> =
                            declared.difference(&actual_set).cloned().collect();
                        if kind_name == "tools" {
                            let memory: BTreeSet<String> =
                                recorded.memory_tools.iter().cloned().collect();
                            unregistered.retain(|name| !memory.contains(name));
                        }
                        if undeclared.is_empty() {
                            report.add(
                                &format!("declared {kind_name}"),
                                true,
                                "matches registrations",
                            );
                        } else {
                            report.add(
                                &format!("declared {kind_name}"),
                                false,
                                format!(
                                    "undeclared {kind_name} registered (not in {manifest_key}): {}",
                                    undeclared.join(", ")
                                ),
                            );
                        }
                        if !unregistered.is_empty() {
                            report.warnings.push(format!(
                                "{manifest_key} declares {} but register() did not register them",
                                unregistered.join(", ")
                            ));
                        }
                    }
                    let mut collisions: Vec<String> = recorded
                        .tools
                        .iter()
                        .filter(|name| hermes_tools::plugins::is_builtin_tool_name(name))
                        .cloned()
                        .collect();
                    collisions.sort();
                    collisions.dedup();
                    if !collisions.is_empty() {
                        let detail = format!(
                            "tool name(s) collide with built-in tools: {}",
                            collisions.join(", ")
                        );
                        if let Some((_, ok, existing)) = report
                            .checks
                            .iter_mut()
                            .find(|(name, _, _)| name == "provides_tools")
                        {
                            if *ok {
                                *ok = false;
                                *existing = detail;
                            } else if !existing.contains(&collisions[0]) {
                                existing.push_str("; ");
                                existing.push_str(&detail);
                            }
                        } else {
                            report.add("built-in tool collisions", false, detail);
                        }
                    }
                }
            }
        }
    }
    let override_hits = core_override_findings(dir);
    report.add(
        "no core override",
        override_hits.is_empty(),
        if override_hits.is_empty() {
            "no runtime rebinds of Hermes core".to_owned()
        } else {
            format!(
                "rebinds Hermes core at runtime (use a public hook, middleware or provider profile): {}{}",
                override_hits.iter().take(8).cloned().collect::<Vec<_>>().join("; "),
                if override_hits.len() > 8 {
                    format!(" (+{} more)", override_hits.len() - 8)
                } else {
                    String::new()
                }
            )
        },
    );
    report.warnings.extend(private_import_warnings(dir));
}

pub(crate) fn validate_dir(dir: &Path) -> ValidationReport {
    validate_dir_inner(dir, true)
}

/// Static admission checks without executing plugin code (doctor supplies its own staged probe).
pub(crate) fn validate_dir_static(dir: &Path) -> ValidationReport {
    validate_dir_inner(dir, false)
}

fn validate_dir_inner(dir: &Path, probe: bool) -> ValidationReport {
    let mut report = ValidationReport::default();
    if !dir.is_dir() {
        report.add("plugin directory", false, "is not a directory");
        return report;
    }
    match manifest_file(dir) {
        None => report.add(
            "manifest",
            false,
            "no plugin.yaml (or portable plugin.json) in the plugin directory",
        ),
        Some(file) => {
            let parsed = fs::read_to_string(&file).ok().and_then(|text| {
                if file
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    serde_json::from_str::<Value>(&text).ok()
                } else {
                    doc::parse_document(&text).ok()
                }
            });
            match parsed {
                None => report.add(
                    "manifest",
                    false,
                    format!(
                        "{} failed to parse",
                        file.file_name().unwrap_or_default().to_string_lossy()
                    ),
                ),
                Some(manifest) if manifest.is_object() => {
                    report.add(
                        "manifest",
                        true,
                        format!(
                            "{} parses",
                            file.file_name().unwrap_or_default().to_string_lossy()
                        ),
                    );
                    check_manifest(&manifest, dir, &mut report, probe);
                    report.isolation = Some(hermes_tools::plugins::audit_plugin_dir(
                        dir,
                        Some(&manifest),
                    ));
                }
                Some(_) => report.add(
                    "manifest",
                    false,
                    format!(
                        "{} must be a mapping",
                        file.file_name().unwrap_or_default().to_string_lossy()
                    ),
                ),
            }
        }
    }
    report
}

pub(crate) fn validate(path: &str, json: bool) -> Result<bool> {
    let dir = Path::new(path);
    let report = validate_dir(dir);
    let ok = report.ok();
    if json {
        let rows = report
            .checks
            .iter()
            .map(|(name, ok, detail)| serde_json::json!({"name": name, "ok": ok, "detail": detail}))
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "checks": rows,
                "warnings": report.warnings,
                "isolation": report.isolation,
            }))?
        );
    } else {
        println!();
        for (name, ok, detail) in &report.checks {
            println!(
                "{} {name}{}",
                if *ok { "\u{2713}" } else { "\u{2717}" },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" \u{2014} {detail}")
                }
            );
        }
        for warning in &report.warnings {
            println!("\u{26a0} {warning}");
        }
        if let Some(isolation) = &report.isolation {
            println!(
                "{} Isolation — {}",
                if isolation.host_ready {
                    "\u{25c6}"
                } else {
                    "\u{25c7}"
                },
                isolation.summary()
            );
            for note in &isolation.notes {
                println!("  \u{00b7} {note}");
            }
        }
        println!();
        println!(
            "{}",
            if ok {
                "Validation passed."
            } else {
                "Validation failed."
            }
        );
    }
    Ok(ok)
}
