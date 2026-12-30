//! `hermes security audit` — on-demand supply-chain audit against OSV.dev.
//!
//! Ports the bounded local discovery and OSV query slice of upstream
//! `hermes_cli/security_audit.py`: exact-pinned plugin requirements, pinned MCP `npx`/`uvx`
//! servers, batch query + vulnerability detail lookup, severity-gated exit status and JSON/human
//! reports. The Python venv scan is not applicable to the standalone Rust binary and stays a gap.
//! Endpoints are injectable through `HERMES_OSV_BATCH_URL` / `HERMES_OSV_VULN_URL` for loopback
//! tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use regex::Regex;
use serde_json::{Value, json};

use hermes_config::security_posture;

const OSV_BATCH_URL: &str = "https://api.osv.dev/v1/querybatch";
const OSV_VULN_URL: &str = "https://api.osv.dev/v1/vulns/{vid}";
const HTTP_TIMEOUT: u64 = 20;

pub struct SecurityAuditArgs {
    pub json: bool,
    pub fail_on: String,
    pub skip_venv: bool,
    pub skip_plugins: bool,
    pub skip_mcp: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Component {
    name: String,
    version: String,
    ecosystem: String,
    source: String,
}

#[derive(Clone, Debug)]
struct Vulnerability {
    osv_id: String,
    severity: String,
    summary: String,
    fixed_versions: Vec<String>,
}

impl Vulnerability {
    fn empty(osv_id: &str) -> Self {
        Self {
            osv_id: osv_id.to_owned(),
            severity: "UNKNOWN".to_owned(),
            summary: String::new(),
            fixed_versions: Vec::new(),
        }
    }
}

fn severity_order(value: &str) -> u8 {
    match value.to_ascii_uppercase().as_str() {
        "LOW" => 1,
        "MODERATE" | "MEDIUM" => 2,
        "HIGH" => 3,
        "CRITICAL" => 4,
        _ => 0,
    }
}

fn match_pins(specs: &[String]) -> Vec<(String, String)> {
    let Ok(pattern) = Regex::new(
        r"^\s*([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]+\])?\s*==\s*([A-Za-z0-9._+!-]+)\s*(?:;.*)?$",
    ) else {
        return Vec::new();
    };
    specs
        .iter()
        .filter_map(|spec| pattern.captures(spec))
        .filter_map(|captures| {
            Some((
                captures.get(1)?.as_str().to_owned(),
                captures.get(2)?.as_str().to_owned(),
            ))
        })
        .collect()
}

fn parse_requirements(text: &str) -> Vec<(String, String)> {
    let specs: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('-'))
        .map(str::to_owned)
        .collect();
    match_pins(&specs)
}

fn parse_pyproject(text: &str) -> Vec<(String, String)> {
    let Ok(pattern) = Regex::new(
        r#"["']([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]+\])?\s*==\s*([A-Za-z0-9._+!-]+)(?:;.*)?["']"#,
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut in_dependencies = false;
    let mut optional_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            optional_section = trimmed.contains("optional-dependencies");
            in_dependencies = false;
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let starts_array =
            trimmed.starts_with("dependencies") || (optional_section && trimmed.contains('='));
        let parsed_line = in_dependencies || starts_array;
        if parsed_line {
            if starts_array && !trimmed.contains(']') {
                in_dependencies = true;
            }
            if in_dependencies && trimmed.contains(']') {
                in_dependencies = false;
            }
            if trimmed.contains("==") {
                for captures in pattern.captures_iter(trimmed) {
                    if let (Some(name), Some(version)) = (captures.get(1), captures.get(2)) {
                        out.push((name.as_str().to_owned(), version.as_str().to_owned()));
                    }
                }
            }
        }
    }
    out
}

fn discover_plugins(root: &Path) -> Vec<Component> {
    let plugins = root.join("plugins");
    let Ok(entries) = fs::read_dir(&plugins) else {
        return Vec::new();
    };
    let mut directories: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
        .collect();
    directories.sort();
    let mut out = Vec::new();
    for directory in directories {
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
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for (name, version) in parser(&text) {
                out.push(Component {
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

fn extract_mcp_component(server_name: &str, command: &str, args: &[String]) -> Option<Component> {
    let command = command.trim().to_ascii_lowercase();
    let launcher = if command.ends_with("npx") {
        "npx"
    } else if command.ends_with("uvx") {
        "uvx"
    } else {
        return None;
    };
    let reference = args.iter().find(|arg| !arg.starts_with('-'))?;
    if launcher == "npx" {
        let pattern =
            Regex::new(r"^(@[A-Za-z0-9._-]+/[A-Za-z0-9._-]+|[A-Za-z0-9._-]+)@([A-Za-z0-9._+-]+)$")
                .ok()?;
        let captures = pattern.captures(reference)?;
        return Some(Component {
            name: captures.get(1)?.as_str().to_owned(),
            version: captures.get(2)?.as_str().to_owned(),
            ecosystem: "npm".to_owned(),
            source: format!("mcp:{server_name}"),
        });
    }
    let pattern = Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._-]*)==([A-Za-z0-9._+!-]+)$").ok()?;
    let captures = pattern.captures(reference)?;
    Some(Component {
        name: captures.get(1)?.as_str().to_owned(),
        version: captures.get(2)?.as_str().to_owned(),
        ecosystem: "PyPI".to_owned(),
        source: format!("mcp:{server_name}"),
    })
}

fn discover_mcp(root: &Path) -> Vec<Component> {
    let Ok(source) = hermes_config::profiles::read_config(root) else {
        return Vec::new();
    };
    let Ok(config) = doc::merged_config(&source) else {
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

fn batch_url() -> String {
    std::env::var("HERMES_OSV_BATCH_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| OSV_BATCH_URL.to_owned())
}

fn vuln_url(vid: &str) -> String {
    match std::env::var("HERMES_OSV_VULN_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        Some(template) => template.replace("{vid}", vid),
        None => OSV_VULN_URL.replace("{vid}", vid),
    }
}

async fn query_batch(
    client: &reqwest::Client,
    components: &[Component],
) -> Result<BTreeMap<usize, Vec<String>>> {
    let queries: Vec<Value> = components
        .iter()
        .map(|component| {
            json!({
                "package": {"name": component.name, "ecosystem": component.ecosystem},
                "version": component.version,
            })
        })
        .collect();
    let mut out = BTreeMap::new();
    for (chunk_index, chunk) in queries.chunks(1000).enumerate() {
        let response = client
            .post(batch_url())
            .json(&json!({"queries": chunk}))
            .send()
            .await
            .context("OSV batch query failed")?;
        if !response.status().is_success() {
            anyhow::bail!(
                "OSV batch query failed: HTTP {}",
                response.status().as_u16()
            );
        }
        let payload: Value = response.json().await.context("decode OSV batch response")?;
        let results = payload
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for (index, result) in results.iter().enumerate() {
            let ids: Vec<String> = result
                .get("vulns")
                .and_then(Value::as_array)
                .map(|vulns| {
                    vulns
                        .iter()
                        .filter_map(|vuln| vuln.get("id").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !ids.is_empty() {
                out.insert(chunk_index * 1000 + index, ids);
            }
        }
    }
    Ok(out)
}

fn severity_from_record(record: &Value) -> String {
    let mut candidates = Vec::new();
    if let Some(severity) = record
        .get("database_specific")
        .and_then(|value| value.get("severity"))
        .and_then(Value::as_str)
    {
        candidates.push(severity.to_ascii_uppercase());
    }
    if let Some(affected) = record.get("affected").and_then(Value::as_array) {
        for entry in affected {
            if let Some(severity) = entry
                .get("ecosystem_specific")
                .and_then(|value| value.get("severity"))
                .and_then(Value::as_str)
            {
                candidates.push(severity.to_ascii_uppercase());
            }
        }
    }
    candidates
        .into_iter()
        .find(|severity| severity_order(severity) > 0)
        .unwrap_or_else(|| "UNKNOWN".to_owned())
}

fn fixed_versions(record: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(affected) = record.get("affected").and_then(Value::as_array) {
        for entry in affected {
            if let Some(ranges) = entry.get("ranges").and_then(Value::as_array) {
                for range in ranges {
                    if let Some(events) = range.get("events").and_then(Value::as_array) {
                        for event in events {
                            if let Some(fixed) = event.get("fixed").and_then(Value::as_str) {
                                let fixed = fixed.to_owned();
                                if !out.contains(&fixed) {
                                    out.push(fixed);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

async fn fetch_detail(client: &reqwest::Client, vid: &str) -> Vulnerability {
    let response = match client.get(vuln_url(vid)).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return Vulnerability::empty(vid),
    };
    let Ok(record) = response.json::<Value>().await else {
        return Vulnerability::empty(vid);
    };
    Vulnerability {
        osv_id: vid.to_owned(),
        severity: severity_from_record(&record),
        summary: record
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        fixed_versions: fixed_versions(&record),
    }
}

fn render_human(findings: &[(Component, Vulnerability)], total: usize) -> String {
    if findings.is_empty() {
        return format!("No known vulnerabilities found across {total} component(s).");
    }
    let mut lines = vec![format!(
        "Found {} known vulnerability finding(s) across {total} component(s):",
        findings.len()
    )];
    lines.push(String::new());
    let mut last_source: Option<&str> = None;
    for (component, vulnerability) in findings {
        if last_source != Some(component.source.as_str()) {
            lines.push(format!("[{}]", component.source));
            last_source = Some(component.source.as_str());
        }
        lines.push(format!(
            "  {:<8}  {}=={}  {}",
            vulnerability.severity, component.name, component.version, vulnerability.osv_id
        ));
        if !vulnerability.summary.is_empty() {
            let summary = if vulnerability.summary.chars().count() <= 100 {
                vulnerability.summary.clone()
            } else {
                let mut shortened: String = vulnerability.summary.chars().take(97).collect();
                shortened.push_str("...");
                shortened
            };
            lines.push(format!("           {summary}"));
        }
        if !vulnerability.fixed_versions.is_empty() {
            lines.push(format!(
                "           fixed in: {}",
                vulnerability
                    .fixed_versions
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    lines.join("\n")
}

fn render_json(
    findings: &[(Component, Vulnerability)],
    total: usize,
    posture_warnings: &[String],
) -> String {
    let payload = json!({
        "total_components_scanned": total,
        "finding_count": findings.len(),
        "findings": findings.iter().map(|(component, vulnerability)| json!({
            "package": component.name,
            "version": component.version,
            "ecosystem": component.ecosystem,
            "source": component.source,
            "vuln_id": vulnerability.osv_id,
            "severity": vulnerability.severity,
            "summary": vulnerability.summary,
            "fixed_versions": vulnerability.fixed_versions,
        })).collect::<Vec<_>>(),
        "posture_warnings": posture_warnings,
    });
    serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
}

fn print_posture_warnings(posture_warnings: &[String]) {
    if posture_warnings.is_empty() {
        return;
    }
    println!();
    println!("Security posture warnings:");
    for line in security_posture::render_lines(posture_warnings) {
        println!("{line}");
    }
}

fn posture_for(root: &Path) -> Vec<String> {
    let config = hermes_config::profiles::read_config(root)
        .ok()
        .and_then(|source| doc::merged_config(&source).ok())
        .unwrap_or_else(|| json!({}));
    security_posture::audit(root, &config)
}

/// Run `hermes security audit`; returns the process exit code.
pub async fn run(root: &Path, args: SecurityAuditArgs) -> i32 {
    let fail_on = args.fail_on.trim().to_ascii_uppercase();
    if !matches!(fail_on.as_str(), "LOW" | "MODERATE" | "HIGH" | "CRITICAL") {
        eprintln!(
            "unknown --fail-on value: {} (choose from: low, moderate, high, critical)",
            args.fail_on.to_ascii_lowercase()
        );
        return 2;
    }
    let posture_warnings = posture_for(root);
    let mut components = Vec::new();
    if !args.skip_plugins {
        components.extend(discover_plugins(root));
    }
    if !args.skip_mcp {
        components.extend(discover_mcp(root));
    }
    // The Rust binary has no Python venv; --skip-venv is accepted for CLI compatibility.
    let _ = args.skip_venv;
    let total = components.len();
    if total == 0 {
        if args.json {
            println!("{}", render_json(&[], 0, &posture_warnings));
        } else {
            println!("No components discovered (everything skipped, or empty environment).");
            print_posture_warnings(&posture_warnings);
        }
        return 0;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("audit failed: {error}");
            return 2;
        }
    };
    let raw = match query_batch(&client, &components).await {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("audit failed: {error:#}");
            return 2;
        }
    };
    let unique: BTreeSet<String> = raw.values().flatten().cloned().collect();
    let mut details: BTreeMap<String, Vulnerability> = BTreeMap::new();
    for vid in unique {
        details.insert(vid.clone(), fetch_detail(&client, &vid).await);
    }
    let mut findings: Vec<(Component, Vulnerability)> = Vec::new();
    for (index, ids) in raw {
        let Some(component) = components.get(index).cloned() else {
            continue;
        };
        for id in ids {
            let vulnerability = details
                .get(&id)
                .cloned()
                .unwrap_or_else(|| Vulnerability::empty(&id));
            findings.push((component.clone(), vulnerability));
        }
    }
    findings.sort_by(|left, right| {
        severity_order(&right.1.severity)
            .cmp(&severity_order(&left.1.severity))
            .then_with(|| left.0.source.cmp(&right.0.source))
            .then_with(|| left.0.name.to_lowercase().cmp(&right.0.name.to_lowercase()))
            .then_with(|| left.1.osv_id.cmp(&right.1.osv_id))
    });
    if args.json {
        println!("{}", render_json(&findings, total, &posture_warnings));
    } else {
        println!("{}", render_human(&findings, total));
        print_posture_warnings(&posture_warnings);
    }
    let threshold = severity_order(&fail_on);
    if findings
        .iter()
        .any(|(_, vulnerability)| severity_order(&vulnerability.severity) >= threshold)
    {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_parsing_matches_exact_pins_only() {
        let pins = parse_requirements(
            "# comment\nrequests==2.25.0 ; python_version >= '3'\nflask>=2.0\npkg[extra]==1.2.3\n-r other.txt\n",
        );
        assert_eq!(
            pins,
            vec![
                ("requests".to_owned(), "2.25.0".to_owned()),
                ("pkg".to_owned(), "1.2.3".to_owned()),
            ]
        );
        assert!(parse_requirements("requests>=2\n").is_empty());
    }

    #[test]
    fn pyproject_dependency_arrays_extract_every_exact_pin() {
        let pins = parse_pyproject(
            "[project]\ndependencies = [\"requests==2.20.0\", \"flask==2.0.1; python_version >= '3'\", \"loose>=1\"]\n[project.optional-dependencies]\ntest = [\"pytest==8.0.0\"]\n",
        );
        assert_eq!(
            pins,
            vec![
                ("requests".to_owned(), "2.20.0".to_owned()),
                ("flask".to_owned(), "2.0.1".to_owned()),
                ("pytest".to_owned(), "8.0.0".to_owned()),
            ]
        );
    }

    #[test]
    fn mcp_pinned_refs_are_extracted_and_unpinned_skipped() {
        let pinned = extract_mcp_component(
            "demo",
            "npx",
            &["-y".to_owned(), "@scope/pkg@1.2.3".to_owned()],
        )
        .unwrap();
        assert_eq!(pinned.name, "@scope/pkg");
        assert_eq!(pinned.version, "1.2.3");
        assert_eq!(pinned.ecosystem, "npm");
        assert_eq!(pinned.source, "mcp:demo");
        assert!(
            extract_mcp_component("demo", "npx", &["-y".to_owned(), "pkg".to_owned()]).is_none()
        );
        let uv = extract_mcp_component(
            "py",
            "/usr/bin/uvx",
            &["--with".to_owned(), "mcp-server==0.4.0".to_owned()],
        )
        .unwrap();
        assert_eq!(uv.name, "mcp-server");
        assert_eq!(uv.version, "0.4.0");
    }

    #[test]
    fn severity_tiers_follow_upstream_order() {
        assert_eq!(severity_order("unknown"), 0);
        assert_eq!(severity_order("low"), 1);
        assert_eq!(severity_order("moderate"), 2);
        assert_eq!(severity_order("medium"), 2);
        assert_eq!(severity_order("high"), 3);
        assert_eq!(severity_order("critical"), 4);
    }
}
