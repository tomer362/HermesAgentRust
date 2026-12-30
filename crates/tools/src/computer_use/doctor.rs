//! `hermes computer-use doctor` — thin client for cua-driver's `health_report` MCP tool
//! (upstream `tools/computer_use/doctor.py`).
//!
//! Drives the stdio JSON-RPC handshake over the injectable [`McpTransport`] seam, calls
//! `health_report` and renders the stable `schema_version="1"` payload. Drivers whose
//! `health_report` is denied/unclassified fall back to a composite report synthesized from
//! `check_permissions`, `list_apps` and CLI probes. Stale-TCC hints, zero-display capture
//! failures, pruned Linux daemon unit exec targets and dead `cua-driver serve` daemons are
//! folded in at the report seam; every probe is deterministic through fake transports/runners.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::computer_use::daemon::{DaemonUnit, cua_daemon_listening};
use crate::computer_use::driver::{DriverRunner, resolve_mcp_invocation};
use crate::computer_use::mcp::{McpClient, McpToolResult, McpTransport};
use crate::computer_use::permissions::stale_tcc_grant_hint;

const STATUS_GLYPH: [(&str, &str); 3] = [("pass", "✅"), ("fail", "❌"), ("skip", "⏭️")];
const OVERALL_GLYPH: [(&str, &str); 3] = [("ok", "✅"), ("degraded", "⚠️"), ("failed", "❌")];
const ZERO_DISPLAY_MSG: &str =
    "ScreenCaptureKit reachable but 0 shareable display(s) — every capture will return 0x0.";
const ZERO_DISPLAY_HINT: &str = "Wake the built-in display, connect a monitor or HDMI dummy dongle (e.g. Headless Ghost), or enable a virtual display (Screen Sharing/VNC, BetterDisplay). Verify with `system_profiler SPDisplaysDataType`.";
const PRUNED_UNIT_HINT: &str = "Point the {kind} at ~/.cua-driver/packages/current/cua-driver — `current` survives upgrades; versioned packages/releases/<version>/ dirs are pruned (only the last 5 are kept)";

static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\d+\.\d+(?:\.\d+)?(?:[-+][\w.]+)?)").expect("semver-ish token regex")
});
static FULL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+\.\d+\.\d+(?:[-+][\w.]+)?)").expect("semver regex"));

/// Wrap a boxed transport so it satisfies `McpClient<T>` generic bounds.
pub struct BoxedMcpTransport(Box<dyn McpTransport>);

impl BoxedMcpTransport {
    pub fn new(transport: Box<dyn McpTransport>) -> Self {
        Self(transport)
    }
}

impl McpTransport for BoxedMcpTransport {
    fn send(&mut self, message: &Value) -> Result<(), String> {
        self.0.send(message)
    }

    fn receive(&mut self, id: u64, timeout: Duration) -> Result<Value, String> {
        self.0.receive(id, timeout)
    }

    fn close(&mut self) {
        self.0.close();
    }
}

/// Reporter context resolved by the CLI/host (kept explicit so tests are deterministic).
pub struct DoctorEnvironment<'a> {
    pub platform: &'a str,
    pub config_dir: Option<std::path::PathBuf>,
    pub home: &'a Path,
    pub wayland_display: bool,
}

impl<'a> DoctorEnvironment<'a> {
    pub fn from_process(platform: &'a str, home: &'a Path) -> Self {
        Self {
            platform,
            config_dir: std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from),
            home,
            wayland_display: std::env::var_os("WAYLAND_DISPLAY").is_some(),
        }
    }
}

enum HealthFailure {
    Unavailable(String),
    Fatal(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoctorOutcome {
    pub report: Value,
    pub identity: Value,
    pub environment: Option<Value>,
}

impl DoctorOutcome {
    pub fn overall(&self) -> &str {
        self.report
            .get("overall")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    pub fn exit_code(&self) -> i32 {
        if self.overall() == "ok" { 0 } else { 1 }
    }

    /// Additive JSON envelope: upstream report keys preserved plus `hermes_identity` and
    /// optional `hermes_environment`.
    pub fn json_payload(&self) -> Value {
        let mut payload = self.report.clone();
        if let Some(object) = payload.as_object_mut() {
            object.insert("hermes_identity".to_owned(), self.identity.clone());
            if let Some(environment) = &self.environment {
                object.insert("hermes_environment".to_owned(), environment.clone());
            }
        }
        payload
    }
}

fn is_valid_health_report(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.contains_key("schema_version")
            && object.contains_key("overall")
            && object.get("checks").is_some_and(Value::is_array)
    })
}

fn first_text(result: &McpToolResult, default: &str) -> String {
    for part in &result.content {
        if part.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return text.trim().to_owned();
        }
    }
    if !result.text.trim().is_empty() {
        return result.text.trim().to_owned();
    }
    default.to_owned()
}

fn extract_health_report(result: &McpToolResult) -> Result<Value, HealthFailure> {
    if result.is_error {
        return Err(HealthFailure::Unavailable(first_text(
            result,
            "health_report returned isError=true",
        )));
    }
    if let Some(structured) = &result.structured_content {
        if is_valid_health_report(structured) {
            return Ok(structured.clone());
        }
        if let Some(object) = structured.as_object() {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            return Err(HealthFailure::Unavailable(format!(
                "health_report structuredContent lacks schema_version/overall/checks (keys={keys:?})"
            )));
        }
    }
    for part in &result.content {
        if part.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<Value>(text)
            && is_valid_health_report(&parsed)
        {
            return Ok(parsed);
        }
    }
    Err(HealthFailure::Fatal(
        "health_report response carried neither structuredContent nor a parseable JSON text block."
            .to_owned(),
    ))
}

fn open_client(
    opener: &mut dyn FnMut() -> Result<Box<dyn McpTransport>, String>,
) -> Result<McpClient<BoxedMcpTransport>, HealthFailure> {
    let transport = opener().map_err(HealthFailure::Fatal)?;
    Ok(McpClient::new(BoxedMcpTransport::new(transport)))
}

fn drive_health_report(
    opener: &mut dyn FnMut() -> Result<Box<dyn McpTransport>, String>,
    include: &[String],
    skip: &[String],
    timeout: Duration,
) -> Result<Value, HealthFailure> {
    let mut client = open_client(opener)?;
    client.initialize(timeout).map_err(HealthFailure::Fatal)?;
    let mut args = Map::new();
    if !include.is_empty() {
        args.insert("include".to_owned(), json!(include));
    }
    if !skip.is_empty() {
        args.insert("skip".to_owned(), json!(skip));
    }
    let result = client
        .call_tool("health_report", Value::Object(args), timeout)
        .map_err(HealthFailure::Fatal)?;
    let report = extract_health_report(&result);
    client.close();
    report
}

#[derive(Clone, Debug, Default, serde::Serialize)]
struct FallbackProbes {
    init_version: Option<String>,
    permissions: Option<Value>,
    permissions_error: Option<String>,
    list_apps_ok: Option<bool>,
    list_apps_error: Option<String>,
    list_apps_count: Option<usize>,
}

fn drive_fallback_probes(
    opener: &mut dyn FnMut() -> Result<Box<dyn McpTransport>, String>,
    timeout: Duration,
) -> Result<FallbackProbes, HealthFailure> {
    let mut client = open_client(opener)?;
    let init = client.initialize(timeout).map_err(HealthFailure::Fatal)?;
    let mut probes = FallbackProbes {
        init_version: init
            .pointer("/serverInfo/version")
            .and_then(Value::as_str)
            .map(str::to_owned),
        ..FallbackProbes::default()
    };
    match client.call_tool("check_permissions", json!({}), timeout) {
        Ok(result) if result.is_error => {
            probes.permissions_error = Some(first_text(&result, "check_permissions isError"));
        }
        Ok(result) => {
            let structured = result.structured();
            if structured.is_object() {
                probes.permissions = Some(structured);
            } else {
                probes.permissions = Some(json!({}));
            }
        }
        Err(error) => probes.permissions_error = Some(error),
    }
    match client.call_tool("list_apps", json!({}), timeout) {
        Ok(result) if result.is_error => {
            probes.list_apps_ok = Some(false);
            probes.list_apps_error = Some(first_text(&result, "list_apps isError"));
        }
        Ok(result) => {
            probes.list_apps_ok = Some(true);
            let structured = result.structured();
            probes.list_apps_count = structured
                .get("apps")
                .and_then(Value::as_array)
                .map(Vec::len);
        }
        Err(error) => {
            probes.list_apps_ok = Some(false);
            probes.list_apps_error = Some(error);
        }
    }
    client.close();
    Ok(probes)
}

enum VersionProbe {
    Outputed { status: i32, text: String },
    Failed(String),
}

fn probe_cli_version(runner: &dyn DriverRunner, binary: &str) -> VersionProbe {
    match runner.run(binary, &["--version"], Duration::from_secs(5), &[]) {
        Ok(output) => VersionProbe::Outputed {
            status: output.status,
            text: format!("{}\n{}", output.stdout, output.stderr),
        },
        Err(error) => VersionProbe::Failed(error),
    }
}

fn first_line(text: &str) -> Option<String> {
    text.trim()
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
}

fn read_cli_version(probe: &VersionProbe) -> Option<String> {
    match probe {
        VersionProbe::Outputed { text, .. } => first_line(text),
        VersionProbe::Failed(_) => None,
    }
}

fn cli_driver_version(probe: &VersionProbe) -> (String, String) {
    match probe {
        VersionProbe::Failed(error) => ("fail".to_owned(), format!("--version failed: {error}")),
        VersionProbe::Outputed { status, text } => {
            let combined = text.trim();
            let failed = *status != 0;
            if failed && combined.is_empty() {
                return ("fail".to_owned(), format!("--version exited {status}"));
            }
            let version = FULL_RE
                .captures(combined)
                .and_then(|capture| capture.get(1))
                .map(|match_| match_.as_str().to_owned())
                .or_else(|| first_line(combined))
                .unwrap_or_else(|| "unknown".to_owned());
            (if failed { "fail" } else { "pass" }.to_owned(), version)
        }
    }
}

fn cli_doctor_snippet(runner: &dyn DriverRunner, binary: &str) -> Option<String> {
    let output = runner
        .run(binary, &["doctor"], Duration::from_secs(8), &[])
        .ok()?;
    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let trimmed = combined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn row_to_json(
    name: &str,
    status: &str,
    message: &str,
    hint: Option<&str>,
    data: Option<Value>,
) -> Value {
    let mut check = json!({"name": name, "status": status, "message": message});
    if let Some(hint) = hint.filter(|value| !value.is_empty())
        && let Some(object) = check.as_object_mut()
    {
        object.insert("hint".to_owned(), json!(hint));
    }
    if let Some(data) = data
        && let Some(object) = check.as_object_mut()
    {
        object.insert("data".to_owned(), data);
    }
    check
}

fn tcc_row(field: &str, label: &str, platform_bound: bool, ctx: &Value) -> Value {
    let platform = ctx["platform"].as_str().unwrap_or("");
    let perms = ctx["perms"].as_object();
    let perm_err = ctx["perm_err"].as_str();
    let Some(perms) = perms else {
        let status = if perm_err.is_some() { "fail" } else { "skip" };
        return row_to_json(
            if field == "accessibility" {
                "tcc_accessibility"
            } else {
                "tcc_screen_recording"
            },
            status,
            perm_err.unwrap_or("check_permissions unavailable"),
            None,
            None,
        );
    };
    let name = if field == "accessibility" {
        "tcc_accessibility"
    } else {
        "tcc_screen_recording"
    };
    match perms.get(field).and_then(Value::as_bool) {
        None => {
            let off_platform = platform_bound && platform != "darwin";
            let message = if off_platform {
                format!("not applicable on {platform}")
            } else {
                format!("{field} field absent from check_permissions")
            };
            row_to_json(name, "skip", &message, None, None)
        }
        Some(false) => row_to_json(
            name,
            "fail",
            &format!("{label} is not granted."),
            Some(&format!(
                "Grant {label} to CuaDriver in System Settings → Privacy & Security."
            )),
            Some(json!({field: false})),
        ),
        Some(true) => {
            let mut data = Map::new();
            data.insert(field.to_owned(), json!(true));
            if field == "screen_recording" {
                let capturable = perms
                    .get("screen_recording_capturable")
                    .and_then(Value::as_bool);
                if let Some(value) = capturable {
                    data.insert("screen_recording_capturable".to_owned(), json!(value));
                }
                if capturable == Some(false) {
                    return row_to_json(
                        name,
                        "fail",
                        "Screen Recording granted but not capturable.",
                        Some(
                            "Screen Recording permission may need a restart of CuaDriver or a re-grant in System Settings.",
                        ),
                        Some(Value::Object(data)),
                    );
                }
            }
            row_to_json(
                name,
                "pass",
                &format!("{label} is granted."),
                None,
                Some(Value::Object(data)),
            )
        }
    }
}

fn ax_capability_row(ctx: &Value) -> Value {
    let probes = &ctx["probes"];
    let ax_granted = ctx["ax_granted"].as_bool().unwrap_or(false);
    let list_ok = probes["list_apps_ok"].as_bool();
    let list_count = probes["list_apps_count"].as_u64();
    match list_ok {
        Some(true) => {
            let message = match list_count {
                Some(count) => format!("list_apps succeeded ({count} apps)"),
                None => "list_apps succeeded".to_owned(),
            };
            row_to_json("ax_capability", "pass", &message, None, None)
        }
        Some(false) => {
            let message = probes["list_apps_error"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "list_apps failed{}",
                        if ax_granted {
                            " despite accessibility grant"
                        } else {
                            ""
                        }
                    )
                });
            row_to_json("ax_capability", "fail", &message, None, None)
        }
        None => {
            if ax_granted {
                row_to_json(
                    "ax_capability",
                    "pass",
                    "inferred from accessibility grant (list_apps not probed)",
                    None,
                    None,
                )
            } else {
                row_to_json("ax_capability", "skip", "not probed", None, None)
            }
        }
    }
}

fn cli_doctor_row(snippet: Option<&str>) -> Option<Value> {
    let snippet = snippet?;
    let lower = snippet.to_ascii_lowercase();
    let status = if lower.contains("[ok") || lower.contains("ok  ]") {
        "pass"
    } else {
        "skip"
    };
    let message = snippet.lines().next().unwrap_or("").trim();
    let data = json!({"snippet": snippet.chars().take(2000).collect::<String>()});
    Some(row_to_json("cli_doctor", status, message, None, Some(data)))
}

fn overall_from(checks: &[Value]) -> &'static str {
    let status_of = |name: &str| {
        checks
            .iter()
            .find(|check| check.get("name").and_then(Value::as_str) == Some(name))
            .and_then(|check| check.get("status").and_then(Value::as_str))
    };
    if status_of("binary_version") != Some("pass") {
        return "failed";
    }
    let tcc_ok = matches!(status_of("tcc_accessibility"), Some("pass" | "skip") | None);
    if tcc_ok
        && !checks
            .iter()
            .any(|check| check.get("status").and_then(Value::as_str) == Some("fail"))
    {
        "ok"
    } else {
        "degraded"
    }
}

fn compose_fallback_report(
    platform: &str,
    version: &VersionProbe,
    reason: &str,
    probes: FallbackProbes,
    doctor_snippet: Option<String>,
) -> Value {
    let (ver_status, ver_value) = cli_driver_version(version);
    let (ver_status, ver_value) = if let Some(init_version) = probes.init_version.clone() {
        ("pass".to_owned(), init_version)
    } else {
        (ver_status, ver_value)
    };
    let perms = probes.permissions.clone().unwrap_or(Value::Null);
    let raw_reason = if reason.trim().is_empty() {
        "health_report unavailable"
    } else {
        reason.trim()
    };
    let reason_short = if raw_reason.chars().count() <= 160 {
        raw_reason.to_owned()
    } else {
        format!("{}...", raw_reason.chars().take(157).collect::<String>())
    };
    let ctx = json!({
        "platform": platform,
        "probes": &probes,
        "perms": perms,
        "perm_err": probes.permissions_error,
        "ax_granted": probes.permissions.as_ref().and_then(|value| value.get("accessibility")).and_then(Value::as_bool).unwrap_or(false),
    });
    let mut checks = Vec::new();
    checks.push(row_to_json(
        "binary_version",
        &ver_status,
        &if ver_status == "pass" {
            format!("cua-driver {ver_value}")
        } else {
            ver_value.clone()
        },
        None,
        None,
    ));
    let platform_supported = matches!(platform, "darwin" | "linux" | "windows");
    checks.push(if platform_supported {
        row_to_json(
            "platform_supported",
            "pass",
            &format!("platform={platform}"),
            None,
            None,
        )
    } else {
        row_to_json(
            "platform_supported",
            "fail",
            &format!("platform={platform} (unsupported)"),
            None,
            None,
        )
    });
    checks.push(row_to_json(
        "session_active",
        "skip",
        "not probed (doctor does not open a cua session)",
        None,
        None,
    ));
    checks.push(tcc_row("accessibility", "Accessibility", false, &ctx));
    checks.push(tcc_row("screen_recording", "Screen Recording", true, &ctx));
    checks.push(ax_capability_row(&ctx));
    checks.push(row_to_json(
        "health_report_path",
        "skip",
        &format!(
            "fallback composite (cua-driver 0.10 unclassified health_report); cause: {reason_short}"
        ),
        None,
        None,
    ));
    if let Some(row) = cli_doctor_row(doctor_snippet.as_deref()) {
        checks.push(row);
    }
    let overall = overall_from(&checks);
    json!({
        "schema_version": "1",
        "platform": platform,
        "driver_version": if ver_status == "pass" { ver_value } else { "?".to_owned() },
        "overall": overall,
        "checks": checks,
        "fallback": true,
        "fallback_reason": if reason.is_empty() { "health_report unavailable" } else { reason },
    })
}

/// Append stale-row recovery to every failed `tcc_*` check (applied to both driver and
/// fallback reports).
pub fn apply_stale_tcc_guard(report: &mut Value) {
    let Some(checks) = report.get_mut("checks").and_then(Value::as_array_mut) else {
        return;
    };
    for check in checks {
        let Some(object) = check.as_object_mut() else {
            continue;
        };
        let field = match object.get("name").and_then(Value::as_str) {
            Some("tcc_accessibility") => "accessibility",
            Some("tcc_screen_recording") => "screen_recording",
            _ => continue,
        };
        if object.get("status").and_then(Value::as_str) != Some("fail") {
            continue;
        }
        let hint = stale_tcc_grant_hint(&[field]);
        if hint.is_empty() {
            continue;
        }
        let existing = object
            .get("hint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let combined = if existing.is_empty() {
            hint
        } else {
            format!("{existing} {hint}")
        };
        object.insert("hint".to_owned(), json!(combined));
    }
}

/// Fail an `ok` `screen_capture_capability` with `display_count=0` and degrade overall.
pub fn apply_display_count_guard(report: &mut Value) {
    let Some(checks) = report.get_mut("checks").and_then(Value::as_array_mut) else {
        return;
    };
    let mut changed = false;
    for check in checks {
        let Some(object) = check.as_object_mut() else {
            continue;
        };
        if object.get("name").and_then(Value::as_str) != Some("screen_capture_capability") {
            continue;
        }
        if object.get("status").and_then(Value::as_str) != Some("pass") {
            continue;
        }
        let zero = object
            .get("data")
            .and_then(|data| data.get("display_count"))
            .and_then(Value::as_i64)
            == Some(0);
        if zero {
            object.insert("status".to_owned(), json!("fail"));
            object.insert("message".to_owned(), json!(ZERO_DISPLAY_MSG));
            object.insert("hint".to_owned(), json!(ZERO_DISPLAY_HINT));
            changed = true;
        }
    }
    if changed
        && report.get("overall").and_then(Value::as_str) == Some("ok")
        && let Some(object) = report.as_object_mut()
    {
        object.insert("overall".to_owned(), json!("degraded"));
    }
}

fn read_unit_exec_lines(text: &str, key: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.lines() {
        let stripped = line.trim();
        if let Some(rest) = stripped.strip_prefix(key)
            && let Some(rest) = rest.strip_prefix('=')
        {
            lines.push(
                rest.split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }
    lines
}

/// Parse Linux systemd user units and XDG autostart entries whose Exec runs `cua-driver`.
pub fn cua_daemon_units(config_dir: Option<&Path>, home: &Path) -> Vec<DaemonUnit> {
    let base = config_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".config"));
    let mut units = Vec::new();
    for (kind, directory, suffix, key) in [
        (
            "systemd user unit",
            base.join("systemd").join("user"),
            ".service",
            "ExecStart",
        ),
        (
            "XDG autostart entry",
            base.join("autostart"),
            ".desktop",
            "Exec",
        ),
    ] {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.is_file() {
                    entry.file_name().to_str().map(str::to_owned)
                } else {
                    None
                }
            })
            .filter(|name| name.ends_with(suffix))
            .collect();
        names.sort();
        for name in names {
            let Ok(text) = std::fs::read_to_string(directory.join(&name)) else {
                continue;
            };
            let text = text.trim_start_matches('\u{feff}');
            for value in read_unit_exec_lines(text, key) {
                let tokens: Vec<&str> = value.split_whitespace().collect();
                let Some(first) = tokens.first() else {
                    continue;
                };
                if !first.contains("cua-driver") {
                    continue;
                }
                let socket = tokens
                    .iter()
                    .enumerate()
                    .take(tokens.len().saturating_sub(1))
                    .find(|(_, token)| **token == "--socket")
                    .map(|(index, _)| tokens[index + 1].replace("%h", &home.display().to_string()));
                let runs_serve = tokens.iter().skip(1).any(|token| *token == "serve");
                units.push(DaemonUnit {
                    kind: kind.to_owned(),
                    unit: name.clone(),
                    exec_target: first.trim_start_matches(['-', '+', ':', '!']).to_owned(),
                    runs_serve,
                    socket,
                });
            }
        }
    }
    units
}

/// `(kind, unit, target)` for daemon units whose cua-driver Exec points at a pruned
/// `packages/releases/<version>/` directory.
pub fn stale_cua_exec_references(
    units: &[DaemonUnit],
    home: &Path,
) -> Vec<(String, String, String)> {
    let home_text = home.display().to_string();
    let mut findings = Vec::new();
    for unit in units {
        let resolved = unit.exec_target.replace("%h", &home_text);
        if resolved.contains("/packages/releases/") && !Path::new(&resolved).exists() {
            findings.push((
                unit.kind.clone(),
                unit.unit.clone(),
                unit.exec_target.clone(),
            ));
        }
    }
    findings
}

/// Append one fail check per stale unit exec reference; degrade overall if it was ok.
pub fn apply_stale_unit_guard(report: &mut Value, stale: &[(String, String, String)]) {
    if stale.is_empty() {
        return;
    }
    if !report.get("checks").is_some_and(Value::is_array) {
        return;
    }
    for (kind, unit, target) in stale {
        let check = row_to_json(
            &format!("daemon unit ({unit})"),
            "fail",
            &format!(
                "Exec targets {target} which no longer exists — a cua-driver upgrade pruned that release directory"
            ),
            Some(&PRUNED_UNIT_HINT.replace("{kind}", kind)),
            None,
        );
        if let Some(checks) = report.get_mut("checks").and_then(Value::as_array_mut) {
            checks.push(check);
        }
    }
    if report.get("overall").and_then(Value::as_str) == Some("ok")
        && let Some(object) = report.as_object_mut()
    {
        object.insert("overall".to_owned(), json!("degraded"));
    }
}

/// Append one check per configured Linux daemon unit whose `cua-driver serve` is not answering.
/// Only configured daemons are probed; unknown probe results add nothing.
pub fn apply_daemon_liveness_guard(
    report: &mut Value,
    platform: &str,
    binary: &str,
    runner: &dyn DriverRunner,
    units: &[DaemonUnit],
) {
    if platform != "linux" || !report.get("checks").is_some_and(Value::is_array) {
        return;
    }
    let mut additions = Vec::new();
    for unit in units {
        if !unit.runs_serve {
            continue;
        }
        let Some(listening) = cua_daemon_listening(runner, binary, unit.socket.as_deref()) else {
            continue;
        };
        let shown = unit.socket.as_deref().unwrap_or("the default socket");
        if listening {
            additions.push(row_to_json(
                &format!("daemon ({})", unit.unit),
                "pass",
                &format!("cua-driver serve is listening on {shown}"),
                None,
                None,
            ));
        } else {
            additions.push(row_to_json(
                &format!("daemon ({})", unit.unit),
                "fail",
                &format!(
                    "{0} is configured to run `cua-driver serve` but no daemon is listening on {shown} — the unit is not running (crash loop, stopped, or never started)",
                    unit.unit
                ),
                Some(&format!(
                    "Check `systemctl --user status {0}` / `journalctl --user -u {0}`; a driver reinstall does not start the daemon and cannot fix a broken unit",
                    unit.unit
                )),
                None,
            ));
        }
    }
    let mut degraded = false;
    for check in additions {
        if check.get("status").and_then(Value::as_str) == Some("fail") {
            degraded = true;
        }
        if let Some(checks) = report.get_mut("checks").and_then(Value::as_array_mut) {
            checks.push(check);
        }
    }
    if degraded
        && report.get("overall").and_then(Value::as_str) == Some("ok")
        && let Some(object) = report.as_object_mut()
    {
        object.insert("overall".to_owned(), json!("degraded"));
    }
}

fn build_identity(binary: &str, version: &VersionProbe, report: &Value) -> Value {
    let cli = read_cli_version(version).unwrap_or_default();
    let report_version = report
        .get("driver_version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let token = |text: &str| -> String {
        if text.is_empty() {
            return String::new();
        }
        TOKEN_RE
            .captures(text)
            .and_then(|capture| capture.get(1))
            .map(|match_| match_.as_str().to_owned())
            .unwrap_or_else(|| text.trim().to_ascii_lowercase())
    };
    let cli_token = token(&cli);
    let report_token = token(&report_version);
    json!({
        "resolved_binary": binary,
        "cli_version": (!cli.is_empty()).then_some(cli),
        "health_report_driver_version": (!report_version.is_empty()).then_some(report_version),
        "version_mismatch": !cli_token.is_empty() && !report_token.is_empty() && cli_token != report_token,
    })
}

/// Build the full doctor report for `binary`: prefer `health_report`, synthesize the fallback
/// composite report on denial, then apply report/guard seams. Returns `Err` for missing binary
/// protocol/spawn failures (exit 2 at the CLI).
pub fn build_doctor_report(
    binary: &str,
    env: &DoctorEnvironment<'_>,
    runner: &dyn DriverRunner,
    mut open_transport: impl FnMut() -> Result<Box<dyn McpTransport>, String>,
    include: &[String],
    skip: &[String],
) -> Result<DoctorOutcome, String> {
    let version = probe_cli_version(runner, binary);
    let timeout = Duration::from_secs(12);
    let mut report = match drive_health_report(&mut open_transport, include, skip, timeout) {
        Ok(report) => report,
        Err(HealthFailure::Unavailable(reason)) => {
            let probes = match drive_fallback_probes(&mut open_transport, timeout) {
                Ok(probes) => probes,
                Err(HealthFailure::Unavailable(error)) | Err(HealthFailure::Fatal(error)) => {
                    return Err(error);
                }
            };
            let snippet = cli_doctor_snippet(runner, binary);
            compose_fallback_report(env.platform, &version, &reason, probes, snippet)
        }
        Err(HealthFailure::Fatal(error)) => return Err(error),
    };
    apply_display_count_guard(&mut report);
    apply_stale_tcc_guard(&mut report);
    if env.platform == "linux" {
        let units = cua_daemon_units(env.config_dir.as_deref(), env.home);
        let stale = stale_cua_exec_references(&units, env.home);
        apply_stale_unit_guard(&mut report, &stale);
        apply_daemon_liveness_guard(&mut report, env.platform, binary, runner, &units);
    }
    let identity = build_identity(binary, &version, &report);
    let environment = (env.platform == "linux" && env.wayland_display)
        .then(|| json!({"scope": "cli_process", "gateway_environment_checked": false}));
    Ok(DoctorOutcome {
        report,
        identity,
        environment,
    })
}

fn glyph<'a>(table: &'a [(&'a str, &'a str)], value: &str) -> &'a str {
    table
        .iter()
        .find(|(key, _)| *key == value)
        .map(|(_, glyph)| *glyph)
        .unwrap_or("•")
}

/// Render a doctor outcome like `cua-driver call health_report` (colors only for known values).
pub fn render_doctor_text(outcome: &DoctorOutcome, color: bool) -> String {
    let report = &outcome.report;
    let platform = report
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let report_version = report
        .get("driver_version")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let overall = outcome.overall();
    let cli_version = outcome
        .identity
        .get("cli_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    let header_version = if cli_version.is_empty() {
        report_version
    } else {
        cli_version
    };
    let known_overall = OVERALL_GLYPH.iter().any(|(key, _)| *key == overall);
    let (red, yellow, green, reset, dim) = if color && known_overall {
        ("\x1b[31m", "\x1b[33m", "\x1b[32m", "\x1b[0m", "\x1b[2m")
    } else {
        ("", "", "", "", "")
    };
    let overall_color = match overall {
        "failed" => red,
        "degraded" => yellow,
        "ok" => green,
        _ => "",
    };
    let status_color = |status: &str| match status {
        "pass" => green,
        "fail" => red,
        "skip" => dim,
        _ => "",
    };
    let mut lines = vec![format!(
        "{} cua-driver {header_version} on {platform} — {overall_color}{overall}{reset}",
        glyph(&OVERALL_GLYPH, overall)
    )];
    if let Some(binary) = outcome
        .identity
        .get("resolved_binary")
        .and_then(Value::as_str)
    {
        lines.push(format!("  {dim}binary: {binary}{reset}"));
    }
    if !cli_version.is_empty()
        && !report_version.is_empty()
        && !report_version.contains(cli_version)
        && !cli_version.contains(report_version)
    {
        lines.push(format!("  {dim}--version: {cli_version}{reset}"));
        lines.push(format!(
            "  {dim}health_report.driver_version: {report_version}{reset}"
        ));
    }
    if outcome.environment.is_some() {
        lines.push(format!("  {dim}environment: current CLI process{reset}"));
        lines.push(format!(
            "  {dim}gateway environment was not checked; active gateway computer_use sessions use that process environment{reset}"
        ));
    }
    if outcome
        .identity
        .get("version_mismatch")
        .and_then(Value::as_bool)
        == Some(true)
    {
        lines.push(format!(
            "  {yellow}⚠️ version mismatch: health_report says {report_version:?} but binary --version is {cli_version:?}{reset}"
        ));
        lines.push(format!(
            "  {dim}→ trust --version / packages/current for debugging; health_report's binary_version check can lag on Windows{reset}"
        ));
    }
    if let Some(checks) = report.get("checks").and_then(Value::as_array) {
        for check in checks {
            let status = check.get("status").and_then(Value::as_str).unwrap_or("?");
            let name = check.get("name").and_then(Value::as_str).unwrap_or("?");
            let message = check.get("message").and_then(Value::as_str).unwrap_or("");
            lines.push(format!(
                "  {} {}{status}{reset} {name}: {message}",
                glyph(&STATUS_GLYPH, status),
                status_color(status)
            ));
            if let Some(hint) = check.get("hint").and_then(Value::as_str)
                && !hint.is_empty()
            {
                lines.push(format!("      → {dim}{hint}{reset}"));
            }
            if let Some(data) = check.get("data").and_then(Value::as_object) {
                for (key, value) in data {
                    let rendered = match value {
                        Value::String(text) => text.clone(),
                        Value::Bool(flag) => flag.to_string(),
                        Value::Number(number) => number.to_string(),
                        Value::Null => "null".to_owned(),
                        other => other.to_string(),
                    };
                    lines.push(format!("      {dim}{key}={rendered}{reset}"));
                }
            }
        }
    }
    lines.join("\n")
}

/// Re-openable MCP transport factory handed to composite health probes.
pub type McpTransportOpener = Box<dyn FnMut() -> Result<Box<dyn McpTransport>, String>>;

/// Production MCP opener using the resolved driver's manifest `mcp_invocation`.
pub fn stdio_transport_opener(
    profile: &Path,
    runner: &std::sync::Arc<dyn DriverRunner>,
    override_cmd: Option<&str>,
) -> Result<(String, McpTransportOpener), String> {
    let binary = crate::computer_use::driver::resolve_cua_driver_cmd(profile, override_cmd)
        .ok_or_else(|| "cua-driver is not installed".to_owned())?;
    let binary_text = binary.to_string_lossy().into_owned();
    let (command, args) = resolve_mcp_invocation(profile, runner, override_cmd)?;
    let opener = Box::new(move || {
        let transport = crate::computer_use::mcp::StdioMcpTransport::spawn(&command, &args, &[])?;
        Ok(Box::new(transport) as Box<dyn McpTransport>)
    });
    Ok((binary_text, opener))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::driver::CommandOutput;
    use crate::computer_use::mcp::FakeMcpTransport;
    use std::sync::{Arc, Mutex};

    struct FakeRunner {
        replies: Mutex<Vec<Result<CommandOutput, String>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<Result<CommandOutput, String>>) -> Self {
            Self {
                replies: Mutex::new(replies),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            args: &[&str],
            _timeout: Duration,
            _env: &[(String, String)],
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.join(" "));
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() {
                Err("no scripted output".to_owned())
            } else {
                replies.remove(0)
            }
        }
    }

    fn ok(stdout: &str) -> Result<CommandOutput, String> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn env<'a>(platform: &'a str, home: &'a Path) -> DoctorEnvironment<'a> {
        DoctorEnvironment {
            platform,
            config_dir: None,
            home,
            wayland_display: false,
        }
    }

    fn transport(results: Vec<Value>) -> Box<dyn McpTransport> {
        Box::new(FakeMcpTransport::new(results))
    }

    fn init_result() -> Value {
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "serverInfo": {"name": "cua-driver", "version": "0.22.0"}
        })
    }

    #[test]
    fn drives_health_report_and_adds_identity_and_guards() {
        let temp = tempfile::tempdir().unwrap();
        let health = json!({
            "schema_version": "1",
            "platform": "linux",
            "driver_version": "0.22.0",
            "overall": "ok",
            "checks": [
                {"name": "tcc_accessibility", "status": "fail", "message": "Accessibility is not granted."},
                {"name": "screen_capture_capability", "status": "pass", "message": "ok", "data": {"display_count": 0}}
            ]
        });
        let runner = FakeRunner::new(vec![ok("cua-driver 0.22.0\n")]);
        let mut opened = 0;
        let outcome = build_doctor_report(
            "cua-driver",
            &env("linux", temp.path()),
            &runner,
            || {
                opened += 1;
                let health = health.clone();
                Ok(transport(vec![
                    init_result(),
                    json!({"structuredContent": health, "content": []}),
                ]))
            },
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(opened, 1);
        assert_eq!(outcome.report["overall"], "degraded");
        let checks = outcome.report["checks"].as_array().unwrap();
        let tcc = checks
            .iter()
            .find(|check| check["name"] == "tcc_accessibility")
            .unwrap();
        assert!(
            tcc["hint"]
                .as_str()
                .unwrap()
                .contains("tccutil reset Accessibility")
        );
        let capture = checks
            .iter()
            .find(|check| check["name"] == "screen_capture_capability")
            .unwrap();
        assert_eq!(capture["status"], "fail");
        assert!(
            capture["message"]
                .as_str()
                .unwrap()
                .contains("0 shareable display")
        );
        assert_eq!(outcome.identity["version_mismatch"], false);
        assert_eq!(outcome.identity["resolved_binary"], "cua-driver");
        assert_eq!(outcome.exit_code(), 1);
        let text = render_doctor_text(&outcome, false);
        assert!(text.contains("cua-driver 0.22.0 on linux"), "{text}");
        assert!(text.contains("tcc_accessibility"), "{text}");
        let payload = outcome.json_payload();
        assert_eq!(
            payload["hermes_identity"]["cli_version"],
            "cua-driver 0.22.0"
        );
    }

    #[test]
    fn denied_health_report_falls_back_to_composite_probes() {
        let temp = tempfile::tempdir().unwrap();
        let runner = FakeRunner::new(vec![
            ok("cua-driver 0.10.0\n"),
            ok("[ok] doctor text\nsecond line\n"),
        ]);
        let mut calls = 0;
        let outcome = build_doctor_report(
            "cua-driver",
            &env("linux", temp.path()),
            &runner,
            || {
                calls += 1;
                if calls == 1 {
                    Ok(transport(vec![
                        init_result(),
                        json!({"isError": true, "structuredContent": {"exit_code": 1}, "content": [{"type": "text", "text": "unclassified"}]}),
                    ]))
                } else {
                    Ok(transport(vec![
                        init_result(),
                        json!({"content": [], "structuredContent": {"accessibility": true, "screen_recording": true, "screen_recording_capturable": true}}),
                        json!({"content": [], "structuredContent": {"apps": [{"name": "Finder"}, {"name": "Safari"}]}}),
                    ]))
                }
            },
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(outcome.report["fallback"], true);
        assert_eq!(outcome.report["overall"], "ok");
        // MCP initialize's serverInfo.version wins over the CLI parse (upstream rule).
        assert_eq!(outcome.report["driver_version"], "0.22.0");
        let checks = outcome.report["checks"].as_array().unwrap();
        let tcc = checks
            .iter()
            .find(|check| check["name"] == "tcc_accessibility")
            .unwrap();
        assert_eq!(tcc["status"], "pass");
        let ax = checks
            .iter()
            .find(|check| check["name"] == "ax_capability")
            .unwrap();
        assert!(ax["message"].as_str().unwrap().contains("2 apps"));
        let cli = checks
            .iter()
            .find(|check| check["name"] == "cli_doctor")
            .unwrap();
        assert_eq!(cli["status"], "pass");
        assert!(outcome.identity["version_mismatch"].as_bool().unwrap());
        let text = render_doctor_text(&outcome, false);
        assert!(
            text.contains("fallback composite") || text.contains("ax_capability"),
            "{text}"
        );
    }

    #[test]
    fn fallback_reports_missing_tcc_and_fatal_protocol_errors() {
        let temp = tempfile::tempdir().unwrap();
        let runner = FakeRunner::new(vec![Err("spawn failed".to_owned())]);
        let outcome = build_doctor_report(
            "cua-driver",
            &env("darwin", temp.path()),
            &runner,
            || {
                Ok(transport(vec![
                    json!({"protocolVersion": "2024-11-05", "capabilities": {}, "serverInfo": {"name": "cua-driver"}}),
                    json!({"isError": true, "content": [{"type": "text", "text": "denied by policy"}]}),
                ]))
            },
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(outcome.report["overall"], "failed");
        assert_eq!(outcome.identity["cli_version"], Value::Null);
        let tcc = outcome.report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "tcc_screen_recording")
            .unwrap()
            .clone();
        assert_eq!(tcc["status"], "fail");
        assert!(
            tcc["hint"]
                .as_str()
                .unwrap()
                .contains("tccutil reset ScreenCapture")
        );

        // A transport that returns malformed health_report content is fatal (exit 2).
        let runner = FakeRunner::new(vec![ok("cua-driver 0.22.0\n")]);
        let error = build_doctor_report(
            "cua-driver",
            &env("linux", temp.path()),
            &runner,
            || Ok(transport(vec![init_result(), json!({"content": []})])),
            &[],
            &[],
        )
        .unwrap_err();
        assert!(error.contains("health_report"), "{error}");
    }

    #[test]
    fn daemon_units_parse_stale_targets_and_liveness_guard() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let config = home.join(".config");
        let systemd = config.join("systemd/user");
        let autostart = config.join("autostart");
        std::fs::create_dir_all(&systemd).unwrap();
        std::fs::create_dir_all(&autostart).unwrap();
        std::fs::write(
            systemd.join("cua-driver.service"),
            "ExecStart=-/home/user/.cua-driver/packages/releases/0.21.0/cua-driver serve --socket %h/run/cua.sock\n",
        )
        .unwrap();
        std::fs::write(
            autostart.join("cua-driver.desktop"),
            "Exec=/home/user/.cua-driver/packages/current/cua-driver serve\n",
        )
        .unwrap();
        let units = cua_daemon_units(Some(&config), &home);
        assert_eq!(units.len(), 2, "{units:?}");
        let system = units
            .iter()
            .find(|unit| unit.kind == "systemd user unit")
            .unwrap();
        assert!(system.runs_serve);
        assert_eq!(
            system.exec_target,
            "/home/user/.cua-driver/packages/releases/0.21.0/cua-driver"
        );
        let expected_socket = format!("{}/run/cua.sock", home.display());
        assert_eq!(system.socket.as_deref(), Some(expected_socket.as_str()));
        let stale = stale_cua_exec_references(&units, &home);
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1, "cua-driver.service");

        let mut report = json!({
            "schema_version": "1",
            "platform": "linux",
            "driver_version": "0.22.0",
            "overall": "ok",
            "checks": []
        });
        apply_stale_unit_guard(&mut report, &stale);
        assert_eq!(report["overall"], "degraded");
        assert_eq!(
            report["checks"][0]["name"],
            "daemon unit (cua-driver.service)"
        );
        assert!(
            report["checks"][0]["hint"]
                .as_str()
                .unwrap()
                .contains("packages/current")
        );

        // Liveness: one dead configured serve daemon degrades an ok report.
        let mut live_report = json!({
            "schema_version": "1",
            "platform": "linux",
            "driver_version": "0.22.0",
            "overall": "ok",
            "checks": []
        });
        let runner = Arc::new(FakeRunner::new(vec![Ok(CommandOutput {
            status: 1,
            stdout: String::new(),
            stderr: "daemon not running".to_owned(),
        })]));
        let probe_units = vec![DaemonUnit {
            kind: "systemd user unit".to_owned(),
            unit: "cua-driver.service".to_owned(),
            exec_target: "/usr/bin/cua-driver".to_owned(),
            runs_serve: true,
            socket: Some("/tmp/cua.sock".to_owned()),
        }];
        apply_daemon_liveness_guard(
            &mut live_report,
            "linux",
            "cua-driver",
            runner.as_ref(),
            &probe_units,
        );
        assert_eq!(live_report["overall"], "degraded");
        assert_eq!(live_report["checks"][0]["status"], "fail");
        // Non-Linux platforms skip daemon liveness entirely.
        let mut mac_report = json!({
            "schema_version": "1",
            "platform": "darwin",
            "driver_version": "0.22.0",
            "overall": "ok",
            "checks": []
        });
        apply_daemon_liveness_guard(
            &mut mac_report,
            "darwin",
            "cua-driver",
            runner.as_ref(),
            &probe_units,
        );
        assert_eq!(mac_report["overall"], "ok");
        assert!(mac_report["checks"].as_array().unwrap().is_empty());
    }
}
