//! Gateway health/diagnostics snapshot producer, cron execution projection and the bounded
//! monitoring runtime (lazy SDK replacement: an injected OTLP/metrics exporter seam).
//!
//! Ported from `agent/monitoring/gateway_health.py`, `cron_health.py`, and the start/shutdown
//! posture of `gateway_health_export.py`. Everything is fail-open: a missing exporter disables the
//! runtime with reason `otlp_unavailable`, and reader/exporter failures never raise into startup.

use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::cron_health::CronHealthSnapshot;
use super::emitter::{MonitoringEmitter, Subscriber};
use super::events::{GatewayDiagnosticEvent, GatewayHealthEvent};
use super::memory_health::{
    MEMORY_PRESSURE_METRIC, MemoryHealthStatus, PREVIOUS_EXIT_METRIC, build_memory_health_metrics,
};
use super::otlp::{
    DiagnosticLogStreamer, EventFilter, MetricSignal, OtlpExporter, OtlpStreamer,
    StreamerSubscription, gateway_export_enabled, gateway_health_event_filter,
    parse_monitoring_config,
};
use super::redaction::redact_bounded;

/// Maximum number of gateway health gauges upstream registers with the OTel meter.
/// Every gauge emitted by the runtime snapshot (gateway + background + memory + cron) MUST be
/// listed here or it is silently dropped by metric export.
pub const OBSERVABLE_METRIC_NAMES: [&str; 20] = [
    "hermes.gateway.up",
    "hermes.gateway.state",
    "hermes.gateway.active_agents",
    "hermes.gateway.busy",
    "hermes.gateway.drainable",
    "hermes.gateway.restart_requested",
    "hermes.gateway.background_work",
    "hermes.gateway.background_delegations",
    "hermes.platform.up",
    "hermes.platform.degraded",
    "hermes.cron.scheduler.heartbeat_age_seconds",
    "hermes.cron.scheduler.last_success_age_seconds",
    "hermes.cron.scheduler.catch_up_occurrences",
    "hermes.cron.jobs.enabled",
    "hermes.cron.jobs.running",
    "hermes.cron.jobs.overdue",
    "hermes.cron.store.writable",
    "hermes.cron.store.skipped_runs",
    PREVIOUS_EXIT_METRIC,
    MEMORY_PRESSURE_METRIC,
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GatewayHealthSnapshot {
    pub metrics: Vec<MetricSignal>,
    pub events: Vec<Value>,
}

const RUNNING_PLATFORM_STATES: [&str; 4] = ["running", "connected", "ok", "ready"];
const FATAL_PLATFORM_STATES: [&str; 5] = ["fatal", "degraded", "error", "failed", "startup_failed"];
const SUPERVISION_MODES: [&str; 6] = ["systemd", "s6", "container", "launchd", "manual", "unknown"];

fn source_logger_re() -> Option<&'static Regex> {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^gateway(?:\.[A-Za-z_][A-Za-z0-9_]*)*$").ok());
    RE.as_ref()
}

pub fn source_logger_for_export(name: &str) -> Option<String> {
    if name.chars().count() <= 128 && source_logger_re().is_some_and(|re| re.is_match(name)) {
        Some(name.to_owned())
    } else {
        None
    }
}

pub fn subsystem_for_logger(logger_name: &str) -> String {
    let parts: Vec<&str> = logger_name.split('.').collect();
    if parts.len() >= 2 && parts[0] == "gateway" && parts[1] == "relay" {
        return "platform.relay".into();
    }
    if parts.len() >= 3 && parts[0] == "gateway" && parts[1] == "platforms" && !parts[2].is_empty()
    {
        return format!("platform.{}", parts[2]);
    }
    if logger_name.starts_with("gateway.platforms") {
        "platform".into()
    } else {
        "gateway".into()
    }
}

pub fn platform_for_subsystem(subsystem: &str) -> Option<String> {
    subsystem
        .strip_prefix("platform.")
        .filter(|platform| !platform.is_empty())
        .map(str::to_owned)
}

fn contains_any(raw: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| raw.contains(needle))
}

pub fn classify_gateway_error(raw: &str) -> String {
    let text = raw.to_lowercase();
    if contains_any(
        &text,
        &["auth", "token", "unauthorized", "forbidden", "401", "403"],
    ) {
        return "auth_failed".into();
    }
    if text.contains("rate") && text.contains("limit") {
        return "rate_limited".into();
    }
    if contains_any(&text, &["timeout", "timed out"]) {
        return "timeout".into();
    }
    if contains_any(
        &text,
        &[
            "network",
            "connection",
            "dns",
            "socket",
            "connect call failed",
            "failed to connect",
            "cannot connect",
            "unreachable",
            "name resolution",
        ],
    ) {
        return "network_error".into();
    }
    if contains_any(&text, &["config", "missing", "invalid"]) {
        return "invalid_config".into();
    }
    if contains_any(&text, &["startup"]) {
        return "startup_failed".into();
    }
    if contains_any(&text, &["fatal"]) {
        return "platform_fatal".into();
    }
    "unknown".into()
}

pub fn classify_exit_reason(
    raw: Option<&str>,
    state: &str,
    restart_requested: bool,
) -> Option<String> {
    if restart_requested {
        return Some("restart_requested".into());
    }
    let state = state.to_lowercase();
    if raw.is_none() && state != "startup_failed" {
        return None;
    }
    let classified = classify_gateway_error(raw.unwrap_or(""));
    if state == "startup_failed" {
        return Some(if classified != "unknown" {
            classified
        } else {
            "startup_failed".into()
        });
    }
    let text = raw.unwrap_or("").to_lowercase();
    if text.contains("signal") || text.contains("sigterm") || text.contains("sigint") {
        return Some("signal".into());
    }
    if state == "stopped" && (text.contains("shutdown") || text.contains("stop")) {
        return Some("planned_stop".into());
    }
    Some(classified)
}

fn bounded_state(raw: Option<&Value>, allowed: &[&str]) -> String {
    let state = raw
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_lowercase();
    if allowed.contains(&state.as_str()) {
        state
    } else {
        "unknown".into()
    }
}

fn optional_state(raw: Option<&Value>, allowed: &[&str]) -> Option<String> {
    raw.map(|_| bounded_state(raw, allowed))
}

fn safe_metric_value(raw: &str, limit: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown".into();
    }
    let redacted = redact_bounded(trimmed, limit);
    if redacted == "[redacted]" || redacted == "[redaction-unavailable]" {
        "unknown".into()
    } else {
        redacted
    }
}

fn coerce_pid(raw: Option<&Value>) -> Option<u32> {
    match raw {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0),
        Some(Value::String(text)) => text.trim().parse::<u32>().ok().filter(|value| *value > 0),
        _ => None,
    }
}

fn parse_active_agents(raw: Option<&Value>) -> u64 {
    match raw {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn platform_map(runtime: &Value) -> Map<String, Value> {
    runtime
        .get("platforms")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Convert gateway runtime state (`gateway_runtime.json`-compatible) into bounded P0 metrics and
/// content-free health/diagnostic events.
pub fn build_gateway_health_snapshot(
    runtime: &Value,
    gateway_running: bool,
    profile: &str,
    install_id: &str,
    version: &str,
    supervision_mode: &str,
) -> GatewayHealthSnapshot {
    let gateway_states = [
        "running",
        "connected",
        "ok",
        "ready",
        "fatal",
        "degraded",
        "error",
        "failed",
        "starting",
        "draining",
        "stopping",
        "stopped",
        "startup_failed",
        "unknown",
    ];
    let platform_states = [
        "running",
        "connected",
        "ok",
        "ready",
        "fatal",
        "degraded",
        "error",
        "failed",
        "connecting",
        "disconnected",
        "disabled",
        "paused",
        "retrying",
        "unknown",
    ];
    let gateway_state = bounded_state(runtime.get("gateway_state"), &gateway_states);
    let active_agents = parse_active_agents(runtime.get("active_agents"));
    let running = gateway_running && gateway_state == "running";
    let busy = running && active_agents > 0;
    let drainable = running;
    let platforms = platform_map(runtime);
    let mode = supervision_mode.to_lowercase();
    let mode = if SUPERVISION_MODES.contains(&mode.as_str()) {
        mode
    } else {
        "unknown".into()
    };
    let base = [
        (
            "service.instance.id",
            super::otlp::safe_instance_id(install_id),
        ),
        ("service.version", safe_metric_value(version, 64)),
        ("hermes.supervision_mode", mode.clone()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect::<std::collections::BTreeMap<_, _>>();
    let metric = |name: &str, value: f64, extra: &[(&str, &str)]| {
        let mut attrs = base.clone();
        for (key, val) in extra {
            attrs.insert((*key).to_owned(), safe_metric_value(val, 128));
        }
        MetricSignal {
            name: name.to_owned(),
            value,
            attributes: attrs,
        }
    };
    let mut metrics = vec![
        metric(
            "hermes.gateway.up",
            f64::from(u8::from(gateway_running)),
            &[],
        ),
        metric("hermes.gateway.active_agents", active_agents as f64, &[]),
        metric("hermes.gateway.busy", f64::from(u8::from(busy)), &[]),
        metric(
            "hermes.gateway.drainable",
            f64::from(u8::from(drainable)),
            &[],
        ),
        metric(
            "hermes.gateway.restart_requested",
            f64::from(u8::from(
                runtime
                    .get("restart_requested")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )),
            &[],
        ),
        metric(
            "hermes.gateway.state",
            1.0,
            &[("hermes.gateway.state", &gateway_state)],
        ),
    ];
    let mut fatal_count = 0u64;
    let mut events = Vec::new();
    for (platform, pdata) in &platforms {
        let value = pdata.as_object().cloned().unwrap_or_default();
        let state = bounded_state(value.get("state"), &platform_states);
        let error_code = classify_gateway_error(
            value
                .get("error_code")
                .or_else(|| value.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let is_degraded = FATAL_PLATFORM_STATES.contains(&state.as_str());
        if is_degraded {
            fatal_count += 1;
        }
        let pattrs = [
            ("hermes.platform", platform.as_str()),
            ("hermes.platform.state", state.as_str()),
        ];
        metrics.push(metric(
            "hermes.platform.up",
            f64::from(u8::from(RUNNING_PLATFORM_STATES.contains(&state.as_str()))),
            &pattrs,
        ));
        metrics.push(metric(
            "hermes.platform.degraded",
            f64::from(u8::from(is_degraded)),
            &[
                ("hermes.platform", platform.as_str()),
                ("hermes.platform.state", state.as_str()),
                ("hermes.error_code", error_code.as_str()),
            ],
        ));
        if is_degraded {
            events.push(
                GatewayDiagnosticEvent {
                    name: "platform.fatal".into(),
                    subsystem: format!("platform.{platform}"),
                    error_class: error_code.clone(),
                    error_code: Some(error_code),
                    platform: Some(platform.clone()),
                    old_state: None,
                    new_state: None,
                    profile: Some(profile.to_owned()),
                    version: Some(version.to_owned()),
                    severity: if state == "fatal" {
                        "error".into()
                    } else {
                        "warning".into()
                    },
                    ts_ns: 0,
                    source_logger: None,
                }
                .to_dict(),
            );
        }
    }
    events.insert(
        0,
        GatewayHealthEvent {
            name: "gateway.health_snapshot".into(),
            gateway_state: Some(gateway_state),
            old_state: None,
            new_state: None,
            exit_reason: None,
            restart_requested: Some(false),
            active_agents,
            gateway_busy: busy,
            gateway_drainable: drainable,
            platform_count: platforms.len() as u64,
            fatal_platform_count: fatal_count,
            profile: Some(profile.to_owned()),
            install_id: Some(install_id.to_owned()),
            version: Some(version.to_owned()),
            supervision_mode: Some(mode),
            pid: coerce_pid(runtime.get("pid")),
            ts_ns: 0,
        }
        .to_dict(),
    );
    GatewayHealthSnapshot { metrics, events }
}

fn lifecycle_events(previous: &Value, current: &Value, profile: &str, version: &str) -> Vec<Value> {
    let gateway_states = [
        "running",
        "connected",
        "ok",
        "ready",
        "fatal",
        "degraded",
        "error",
        "failed",
        "starting",
        "draining",
        "stopping",
        "stopped",
        "startup_failed",
        "unknown",
    ];
    let old_state = optional_state(previous.get("gateway_state"), &gateway_states);
    let new_state = optional_state(current.get("gateway_state"), &gateway_states);
    if old_state == new_state {
        return Vec::new();
    }
    let Some(new_state) = new_state else {
        return Vec::new();
    };
    let restart_requested = current
        .get("restart_requested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let health = |name: &str| {
        GatewayHealthEvent {
            name: name.into(),
            gateway_state: Some(new_state.clone()),
            old_state: old_state.clone(),
            new_state: Some(new_state.clone()),
            exit_reason: classify_exit_reason(
                current.get("exit_reason").and_then(Value::as_str),
                &new_state,
                restart_requested,
            ),
            restart_requested: Some(restart_requested),
            active_agents: parse_active_agents(current.get("active_agents")),
            gateway_busy: false,
            gateway_drainable: false,
            platform_count: 0,
            fatal_platform_count: 0,
            profile: Some(profile.to_owned()),
            install_id: None,
            version: Some(version.to_owned()),
            supervision_mode: None,
            pid: coerce_pid(current.get("pid")),
            ts_ns: 0,
        }
        .to_dict()
    };
    let mut out = vec![health("gateway.lifecycle")];
    if new_state == "startup_failed" {
        let error_class = classify_gateway_error(
            current
                .get("exit_reason")
                .and_then(Value::as_str)
                .unwrap_or("startup_failed"),
        );
        out.push(
            GatewayDiagnosticEvent {
                name: "gateway.startup_failed".into(),
                subsystem: "gateway".into(),
                error_class: error_class.clone(),
                error_code: Some(error_class),
                platform: None,
                old_state: None,
                new_state: None,
                profile: Some(profile.to_owned()),
                version: Some(version.to_owned()),
                severity: "error".into(),
                ts_ns: 0,
                source_logger: None,
            }
            .to_dict(),
        );
    }
    if new_state == "stopped" {
        out.push(health("gateway.exit"));
    }
    out
}

fn platform_events(previous: &Value, current: &Value, profile: &str, version: &str) -> Vec<Value> {
    let platform_states = [
        "running",
        "connected",
        "ok",
        "ready",
        "fatal",
        "degraded",
        "error",
        "failed",
        "connecting",
        "disconnected",
        "disabled",
        "paused",
        "retrying",
        "unknown",
    ];
    let old_platforms = platform_map(previous);
    let mut out = Vec::new();
    for (platform, pdata) in platform_map(current) {
        let pdata = pdata.as_object().cloned().unwrap_or_default();
        let prev = old_platforms
            .get(&platform)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let old_state = optional_state(prev.get("state"), &platform_states);
        let new_state = optional_state(pdata.get("state"), &platform_states);
        if old_state == new_state {
            continue;
        }
        let Some(new_state) = new_state else {
            continue;
        };
        let error_code = classify_gateway_error(
            pdata
                .get("error_code")
                .or_else(|| pdata.get("error_message"))
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let severity = if matches!(new_state.as_str(), "fatal" | "failed" | "error") {
            "error"
        } else {
            "warning"
        };
        out.push(
            GatewayDiagnosticEvent {
                name: "platform.state_change".into(),
                subsystem: format!("platform.{platform}"),
                error_class: error_code.clone(),
                error_code: Some(error_code.clone()),
                platform: Some(platform.clone()),
                old_state: old_state.clone(),
                new_state: Some(new_state.clone()),
                profile: Some(profile.to_owned()),
                version: Some(version.to_owned()),
                severity: severity.into(),
                ts_ns: 0,
                source_logger: None,
            }
            .to_dict(),
        );
        if FATAL_PLATFORM_STATES.contains(&new_state.as_str()) {
            out.push(
                GatewayDiagnosticEvent {
                    name: "platform.fatal".into(),
                    subsystem: format!("platform.{platform}"),
                    error_class: error_code.clone(),
                    error_code: Some(error_code),
                    platform: Some(platform),
                    old_state: old_state.clone(),
                    new_state: Some(new_state),
                    profile: Some(profile.to_owned()),
                    version: Some(version.to_owned()),
                    severity: severity.into(),
                    ts_ns: 0,
                    source_logger: None,
                }
                .to_dict(),
            );
        }
    }
    out
}

/// Immediate content-free events for a gateway runtime-status transition.
pub fn runtime_status_events(
    previous: &Value,
    current: &Value,
    profile: &str,
    version: &str,
) -> Vec<Value> {
    let mut events = lifecycle_events(previous, current, profile, version);
    events.extend(platform_events(previous, current, profile, version));
    events
}

/// Additional runtime snapshot sources appended to the gateway health snapshot
/// (`_read_runtime_snapshot` upstream): background task/slot counts, memory-health gauges and
/// the cron health snapshot. Appended metrics reuse the gateway snapshot's base attributes.
pub struct HealthSnapshotExtras<'a> {
    pub memory: Option<&'a MemoryHealthStatus>,
    pub cron: Option<&'a CronHealthSnapshot>,
    pub background_work: u64,
    pub background_delegations: u64,
}

/// Append background, memory and cron gauges to an existing gateway snapshot in upstream order.
pub fn extend_gateway_health_snapshot(
    base_snapshot: &mut GatewayHealthSnapshot,
    extras: HealthSnapshotExtras<'_>,
) {
    let base_attributes = base_snapshot
        .metrics
        .first()
        .map(|metric| metric.attributes.clone())
        .unwrap_or_default();
    for (name, value) in [
        ("hermes.gateway.background_work", extras.background_work),
        (
            "hermes.gateway.background_delegations",
            extras.background_delegations,
        ),
    ] {
        base_snapshot.metrics.push(MetricSignal {
            name: name.to_owned(),
            value: value as f64,
            attributes: base_attributes.clone(),
        });
    }
    if let Some(memory) = extras.memory {
        base_snapshot
            .metrics
            .extend(build_memory_health_metrics(&base_attributes, memory));
    }
    if let Some(cron) = extras.cron {
        base_snapshot.metrics.extend(cron.metrics.iter().cloned());
    }
}

fn current_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
        })
}

/// Project a gateway-owned warning/error log record into a content-free diagnostic event
/// (upstream `GatewayDiagnosticLogHandler`). Returns `None` for non-gateway loggers or levels
/// below WARNING; the log message body is only classified into a bounded error class and never
/// exported. `hermes_agent.` canonical prefixes are stripped like `canonical_logger_name`.
pub fn gateway_log_event(
    logger_name: &str,
    level: &str,
    message: &str,
    profile: &str,
    version: &str,
) -> Option<Value> {
    let name = logger_name
        .strip_prefix("hermes_agent.")
        .unwrap_or(logger_name);
    if name != "gateway" && !name.starts_with("gateway.") {
        return None;
    }
    let level = level.trim().to_ascii_lowercase();
    let severity = match level.as_str() {
        "warning" | "warn" => "warning",
        "error" => "error",
        "critical" => "critical",
        _ => return None,
    };
    let subsystem = subsystem_for_logger(name);
    let error_class = classify_gateway_error(message);
    Some(
        GatewayDiagnosticEvent {
            name: format!("gateway.log.{severity}"),
            subsystem: subsystem.clone(),
            error_class: error_class.clone(),
            error_code: Some(error_class),
            platform: platform_for_subsystem(&subsystem),
            old_state: None,
            new_state: None,
            profile: Some(profile.to_owned()),
            version: Some(version.to_owned()),
            severity: severity.to_owned(),
            ts_ns: current_ns(),
            source_logger: source_logger_for_export(name),
        }
        .to_dict(),
    )
}

/// Emit a gateway warning/error log record through the process monitoring emitter (fail-open).
pub fn emit_gateway_log_event(
    logger_name: &str,
    level: &str,
    message: &str,
    profile: &str,
    version: &str,
) -> bool {
    let Some(event) = gateway_log_event(logger_name, level, message, profile, version) else {
        return false;
    };
    super::emitter::emit(event)
}

const KNOWN_CRON_STATUSES: [&str; 7] = [
    "claimed",
    "running",
    "completed",
    "failed",
    "unknown",
    "cancelled",
    "missed",
];
const KNOWN_CRON_SOURCES: [&str; 3] = ["builtin", "direct", "external"];
const KNOWN_DELIVERY_OUTCOMES: [&str; 6] = [
    "queued",
    "delivered",
    "failed",
    "suppressed",
    "suppressed_acked",
    "not_configured",
];

fn cron_auth_re() -> Option<&'static Regex> {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:authentication|authenticated|authenticate|authorization|authorized|authorize|unauthorized|forbidden|bearer|401|403)\b|\b(?:access|api|refresh) token\b",
        )
        .ok()
    });
    RE.as_ref()
}

pub fn classify_cron_error(raw: &str) -> String {
    let text = raw.to_lowercase();
    if cron_auth_re().is_some_and(|re| re.is_match(&text)) {
        return "auth_failed".into();
    }
    let rules: [(&[&str], &str); 7] = [
        (&["rate limit", "429", "quota"], "rate_limited"),
        (&["timeout", "timed out"], "timeout"),
        (
            &["network", "connection", "dns", "socket", "unreachable"],
            "network_error",
        ),
        (&["dispatch", "executor"], "dispatch_failed"),
        (&["interrupt", "owner exited", "restarted"], "interrupted"),
        (&["empty response"], "empty_response"),
        (&["config", "missing", "invalid"], "invalid_config"),
    ];
    for (needles, label) in rules {
        if contains_any(&text, needles) {
            return label.into();
        }
    }
    "unknown".into()
}

fn parse_timestamp(raw: Option<&str>) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    raw.filter(|text| !text.is_empty())
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
}

fn duration_ms(record: &Value) -> Option<u64> {
    let started = parse_timestamp(
        record
            .get("started_at")
            .and_then(Value::as_str)
            .or_else(|| record.get("claimed_at").and_then(Value::as_str)),
    );
    let finished = parse_timestamp(record.get("finished_at").and_then(Value::as_str));
    let ms = finished?.signed_duration_since(started?).num_milliseconds();
    u64::try_from(ms.max(0)).ok()
}

/// Content-free durable cron execution lifecycle projection.
pub fn project_execution_event(record: &Value, delivery_outcome: Option<&str>) -> Value {
    let raw_status = record
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_lowercase();
    let status = if KNOWN_CRON_STATUSES.contains(&raw_status.as_str()) {
        raw_status
    } else {
        "unknown".into()
    };
    let raw_source = record
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_lowercase();
    let source = if KNOWN_CRON_SOURCES.contains(&raw_source.as_str()) {
        raw_source
    } else if raw_source == "unknown" {
        "unknown".into()
    } else {
        "external".into()
    };
    let outcome = delivery_outcome
        .map(str::to_lowercase)
        .filter(|value| KNOWN_DELIVERY_OUTCOMES.contains(&value.as_str()));
    let error_class = if matches!(status.as_str(), "failed" | "unknown") {
        Some(classify_cron_error(
            record.get("error").and_then(Value::as_str).unwrap_or(""),
        ))
    } else {
        None
    };
    let job_id = record.get("job_id").and_then(Value::as_str).unwrap_or("");
    let event = super::events::CronExecutionEvent {
        status,
        job_key: super::otlp::safe_instance_id(job_id),
        source,
        duration_ms: duration_ms(record),
        delivery_outcome: outcome,
        error_class,
        ts_ns: 0,
    };
    let mut value = event.to_dict();
    if let Some(object) = value.as_object_mut() {
        object.remove("ts_ns");
        object.insert("ts_ns".into(), json!(now_ns()));
    }
    value
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
        })
}

/// Minimum periodic metric/log export interval upstream enforces with `max(5, seconds)`.
pub const MIN_EXPORT_INTERVAL_SECONDS: f64 = 5.0;

/// Snapshot provider injected by hosts/tests.
pub type SnapshotProvider = Arc<dyn Fn() -> GatewayHealthSnapshot + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeriodicExportDue {
    pub metrics: bool,
    pub events: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeriodicExportOutcome {
    pub due: PeriodicExportDue,
    pub metrics_exported: usize,
    pub events_emitted: usize,
}

/// Deterministic periodic export schedule mirroring the SDK `PeriodicExportingMetricReader`
/// (`export_interval_seconds`, min 5 s) and the diagnostics snapshot loop
/// (`logs_export_interval_seconds`, min 5 s). The host passes explicit `now` seconds so tests
/// advance time without sleeps; overruns re-baseline to `now + interval`.
#[derive(Clone, Debug, PartialEq)]
pub struct PeriodicExportState {
    pub metrics_enabled: bool,
    pub events_enabled: bool,
    pub metrics_interval_seconds: f64,
    pub events_interval_seconds: f64,
    next_metrics: Option<f64>,
    next_events: Option<f64>,
}

impl PeriodicExportState {
    pub fn from_config(config: &Value, now: f64) -> Self {
        let parsed = parse_monitoring_config(config);
        let export = parsed.gateway_health_export;
        let metrics_interval_seconds = export
            .export_interval_seconds
            .max(MIN_EXPORT_INTERVAL_SECONDS as i64) as f64;
        let events_interval_seconds = export
            .logs_export_interval_seconds
            .max(MIN_EXPORT_INTERVAL_SECONDS as i64) as f64;
        let metrics_enabled = export.metrics_enabled;
        let events_enabled = export.diagnostic_events_enabled;
        Self {
            metrics_enabled,
            events_enabled,
            metrics_interval_seconds,
            events_interval_seconds,
            next_metrics: metrics_enabled.then_some(now + metrics_interval_seconds),
            next_events: events_enabled.then_some(now + events_interval_seconds),
        }
    }

    pub fn due(&self, now: f64) -> PeriodicExportDue {
        PeriodicExportDue {
            metrics: self.next_metrics.is_some_and(|due| now >= due),
            events: self.next_events.is_some_and(|due| now >= due),
        }
    }

    /// Return which signals are due at `now` and re-baseline their next deadlines.
    pub fn advance(&mut self, now: f64) -> PeriodicExportDue {
        let due = self.due(now);
        if due.metrics {
            self.next_metrics = Some(now + self.metrics_interval_seconds);
        }
        if due.events {
            self.next_events = Some(now + self.events_interval_seconds);
        }
        due
    }

    pub fn next_due(&self) -> Option<f64> {
        match (self.next_metrics, self.next_events) {
            (Some(metrics), Some(events)) => Some(metrics.min(events)),
            (Some(metrics), None) => Some(metrics),
            (None, Some(events)) => Some(events),
            (None, None) => None,
        }
    }

    pub fn seconds_until_next(&self, now: f64) -> Option<f64> {
        self.next_due().map(|due| (due - now).max(0.0))
    }
}

#[derive(Clone)]
struct PeriodicCore {
    enabled: bool,
    metrics_enabled: bool,
    diagnostics_on: bool,
    exporter: Option<Arc<dyn OtlpExporter>>,
    emitter: Option<Arc<MonitoringEmitter>>,
    snapshot_provider: Option<SnapshotProvider>,
}

fn export_metrics_guarded(exporter: &Arc<dyn OtlpExporter>, metrics: &[MetricSignal]) -> usize {
    if metrics.is_empty() {
        return 0;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exporter.export_metrics(metrics)
    })) {
        Ok(Ok(count)) => count.min(metrics.len()),
        Ok(Err(_)) | Err(_) => 0,
    }
}

impl PeriodicCore {
    fn tick(&self, now: f64, state: &mut PeriodicExportState) -> PeriodicExportOutcome {
        let due = state.advance(now);
        let mut outcome = PeriodicExportOutcome {
            due,
            ..PeriodicExportOutcome::default()
        };
        if !self.enabled || !(due.metrics || due.events) {
            return outcome;
        }
        let metrics_due = due.metrics && self.metrics_enabled;
        let events_due = due.events && self.diagnostics_on;
        if !metrics_due && !events_due {
            return outcome;
        }
        let Some(provider) = &self.snapshot_provider else {
            return outcome;
        };
        let snapshot = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider())) {
            Ok(snapshot) => snapshot,
            Err(_) => return outcome,
        };
        if metrics_due && let Some(exporter) = &self.exporter {
            outcome.metrics_exported = export_metrics_guarded(exporter, &snapshot.metrics);
        }
        if events_due && let Some(emitter) = &self.emitter {
            for event in snapshot.events {
                if emitter.emit(event) {
                    outcome.events_emitted += 1;
                }
            }
        }
        outcome
    }
}

/// Cloneable periodic driver hosts can own on a background thread without holding the runtime
/// lock. `tick(now)` performs due metric snapshots and diagnostics event emission.
pub struct PeriodicExporter {
    core: PeriodicCore,
    state: PeriodicExportState,
}

impl PeriodicExporter {
    pub fn tick(&mut self, now: f64) -> PeriodicExportOutcome {
        self.core.tick(now, &mut self.state)
    }

    pub fn state(&self) -> &PeriodicExportState {
        &self.state
    }

    pub fn next_due(&self) -> Option<f64> {
        self.state.next_due()
    }

    pub fn seconds_until_next(&self, now: f64) -> Option<f64> {
        self.state.seconds_until_next(now)
    }
}

/// Standalone monitored runtime: attaches OTLP span/log subscribers and owns one injected metrics
/// exporter. `enabled=false` with a reason on disabled config or unavailable exporter.
pub struct MonitoringRuntime {
    pub enabled: bool,
    pub reason: String,
    pub metrics_enabled: bool,
    pub diagnostic_events_enabled: bool,
    exporter: Option<Arc<dyn OtlpExporter>>,
    emitter: Option<Arc<MonitoringEmitter>>,
    span_subscription: Option<StreamerSubscription>,
    log_streamer: Option<Arc<DiagnosticLogStreamer>>,
    log_callback: Option<Subscriber>,
    streamer: Option<Arc<OtlpStreamer>>,
    config: Value,
    snapshot_provider: Option<SnapshotProvider>,
}

impl MonitoringRuntime {
    pub fn disabled(reason: &str) -> Self {
        Self {
            enabled: false,
            reason: reason.to_owned(),
            metrics_enabled: false,
            diagnostic_events_enabled: false,
            exporter: None,
            emitter: None,
            span_subscription: None,
            log_streamer: None,
            log_callback: None,
            streamer: None,
            config: Value::Null,
            snapshot_provider: None,
        }
    }

    /// Start from config and an optional injected exporter. Never raises/panics: config errors or
    /// an absent exporter produce a disabled runtime with a reason.
    pub fn start(
        config: &Value,
        exporter: Option<Arc<dyn OtlpExporter>>,
        emitter: &Arc<MonitoringEmitter>,
    ) -> Self {
        Self::start_with_snapshot(config, exporter, emitter, None)
    }

    pub fn start_with_snapshot(
        config: &Value,
        exporter: Option<Arc<dyn OtlpExporter>>,
        emitter: &Arc<MonitoringEmitter>,
        snapshot_provider: Option<SnapshotProvider>,
    ) -> Self {
        if !gateway_export_enabled(config) {
            return Self::disabled("disabled");
        }
        let parsed = parse_monitoring_config(config);
        let metrics_enabled = parsed.gateway_health_export.metrics_enabled;
        let diagnostics_on = parsed.gateway_health_export.diagnostic_events_enabled;
        let Some(exporter) = exporter else {
            return Self::disabled("otlp_unavailable");
        };
        let mut runtime = Self {
            enabled: true,
            reason: "enabled".into(),
            metrics_enabled,
            diagnostic_events_enabled: diagnostics_on,
            exporter: Some(exporter.clone()),
            emitter: Some(Arc::clone(emitter)),
            span_subscription: None,
            log_streamer: None,
            log_callback: None,
            streamer: None,
            config: config.clone(),
            snapshot_provider: snapshot_provider.clone(),
        };
        if diagnostics_on {
            let filter: EventFilter = gateway_health_event_filter();
            let streamer = Arc::new(OtlpStreamer::from_config(
                config,
                exporter.clone(),
                Some(filter),
                "gateway_monitoring",
            ));
            let subscription = StreamerSubscription::attach(emitter, Arc::clone(&streamer));
            let log_streamer = Arc::new(DiagnosticLogStreamer::from_config(config, exporter));
            let log_callback = log_streamer.subscriber();
            emitter.subscribe(Arc::clone(&log_callback));
            runtime.streamer = Some(streamer);
            runtime.span_subscription = Some(subscription);
            runtime.log_streamer = Some(log_streamer);
            runtime.log_callback = Some(log_callback);
        }
        if let Some(provider) = snapshot_provider {
            let snapshot = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider()))
                .unwrap_or_else(|_| GatewayHealthSnapshot::default());
            if metrics_enabled {
                runtime.export_metrics_once(&snapshot);
            }
            if diagnostics_on {
                for event in snapshot.events {
                    emitter.emit(event);
                }
            }
        }
        runtime
    }

    pub fn export_metrics_once(&self, snapshot: &GatewayHealthSnapshot) -> usize {
        if !self.enabled || !self.metrics_enabled {
            return 0;
        }
        let Some(exporter) = &self.exporter else {
            return 0;
        };
        export_metrics_guarded(exporter, &snapshot.metrics)
    }

    fn periodic_core(&self) -> PeriodicCore {
        PeriodicCore {
            enabled: self.enabled,
            metrics_enabled: self.metrics_enabled,
            diagnostics_on: self.diagnostic_events_enabled,
            exporter: self.exporter.clone(),
            emitter: self.emitter.clone(),
            snapshot_provider: self.snapshot_provider.clone(),
        }
    }

    /// Deterministic periodic tick driven by a host/test clock in unix seconds.
    pub fn tick_periodic(
        &self,
        now: f64,
        state: &mut PeriodicExportState,
    ) -> PeriodicExportOutcome {
        self.periodic_core().tick(now, state)
    }

    /// Build the periodic driver for the host background worker / deterministic tests.
    pub fn periodic_exporter(&self, now: f64) -> PeriodicExporter {
        PeriodicExporter {
            core: self.periodic_core(),
            state: PeriodicExportState::from_config(&self.config, now),
        }
    }

    pub fn streamer(&self) -> Option<&Arc<OtlpStreamer>> {
        self.streamer.as_ref()
    }

    pub fn log_streamer(&self) -> Option<&Arc<DiagnosticLogStreamer>> {
        self.log_streamer.as_ref()
    }

    pub fn shutdown(&mut self) {
        if let Some(subscription) = self.span_subscription.take() {
            subscription.unsubscribe();
        }
        if let (Some(emitter), Some(callback)) = (self.emitter.as_ref(), self.log_callback.take()) {
            emitter.unsubscribe(&callback);
        }
        if let Some(exporter) = self.exporter.take() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| exporter.shutdown()));
        }
        self.streamer = None;
        self.log_streamer = None;
        self.enabled = false;
    }
}

impl Drop for MonitoringRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Factory seam for host wiring/tests: builds an exporter from the parsed monitoring config when
/// one is configured. The shipped default returns `None` (no OTel SDK bundled).
pub type ExporterFactory = dyn Fn(&Value) -> Option<Arc<dyn OtlpExporter>>;

pub fn configured_exporter(
    config: &Value,
    factory: Option<&ExporterFactory>,
) -> Option<Arc<dyn OtlpExporter>> {
    if !gateway_export_enabled(config) {
        return None;
    }
    factory.and_then(|factory| factory(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitoring::emitter::MonitoringEmitter;
    use crate::monitoring::events::CRON_EXECUTION;
    use crate::monitoring::otlp::{LogSignal, SpanSignal};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Recorder {
        spans: Mutex<Vec<SpanSignal>>,
        metrics: Mutex<Vec<MetricSignal>>,
        logs: Mutex<Vec<LogSignal>>,
        shutdown: AtomicBool,
    }

    impl OtlpExporter for Recorder {
        fn export_spans(&self, spans: &[SpanSignal]) -> Result<usize, String> {
            self.spans.lock().unwrap().extend_from_slice(spans);
            Ok(spans.len())
        }

        fn export_metrics(&self, metrics: &[MetricSignal]) -> Result<usize, String> {
            self.metrics.lock().unwrap().extend_from_slice(metrics);
            Ok(metrics.len())
        }

        fn export_logs(&self, logs: &[LogSignal]) -> Result<usize, String> {
            self.logs.lock().unwrap().extend_from_slice(logs);
            Ok(logs.len())
        }

        fn shutdown(&self) {
            self.shutdown.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn health_snapshot_matches_upstream_metrics_and_redacts() {
        let runtime = json!({
            "gateway_state": "running",
            "active_agents": "2",
            "restart_requested": false,
            "pid": 4242,
            "platforms": {
                "slack": {"state": "fatal", "error_code": "Bearer secret-token alice@example.com"},
                "telegram": {"state": "running"}
            }
        });
        let snapshot =
            build_gateway_health_snapshot(&runtime, true, "coder", "install-1", "1.2.3", "systemd");
        let metric = |name: &str| {
            snapshot
                .metrics
                .iter()
                .find(|metric| metric.name == name)
                .unwrap()
        };
        assert_eq!(metric("hermes.gateway.up").value, 1.0);
        assert_eq!(metric("hermes.gateway.active_agents").value, 2.0);
        assert_eq!(metric("hermes.gateway.busy").value, 1.0);
        assert_eq!(
            metric("hermes.gateway.state").attributes["hermes.gateway.state"],
            "running"
        );
        assert_eq!(metric("hermes.platform.up").value, 0.0);
        assert_eq!(metric("hermes.platform.degraded").value, 1.0);
        assert!(!format!("{:?}", snapshot).contains("secret-token"));
        assert!(!format!("{:?}", snapshot).contains("alice@example.com"));
        let health = &snapshot.events[0];
        assert_eq!(health["event"], "gateway_health");
        assert_eq!(health["fatal_platform_count"], 1);
        assert!(
            snapshot
                .events
                .iter()
                .any(|ev| ev["event"] == "gateway_diagnostic")
        );
    }

    #[test]
    fn cron_projection_is_opaque_bounded_and_content_free() {
        let event = project_execution_event(
            &json!({
                "job_id": "Payroll for alice@example.com and token top-secret-token",
                "source": "builtin",
                "status": "failed",
                "claimed_at": "2026-07-24T12:00:00+00:00",
                "started_at": "2026-07-24T12:00:01+00:00",
                "finished_at": "2026-07-24T12:00:03.250000+00:00",
                "error": "Bearer top-secret-token rejected for alice@example.com"
            }),
            Some("failed"),
        );
        assert_eq!(event["event"], CRON_EXECUTION);
        assert_eq!(event["status"], "failed");
        let job_key = event["job_key"].as_str().unwrap();
        assert!(job_key.starts_with("sha256:"));
        assert_eq!(job_key.len(), "sha256:".len() + 24);
        assert_eq!(event["duration_ms"], 2250);
        assert_eq!(event["delivery_outcome"], "failed");
        assert_eq!(event["error_class"], "auth_failed");
        let serialized = event.to_string();
        assert!(!serialized.contains("alice@example.com"));
        assert!(!serialized.contains("top-secret-token"));
        assert!(!serialized.contains("job_id"));
    }

    #[test]
    fn cron_error_classification_avoids_auth_substring_false_positives() {
        for message in ["oauth refresh failed", "tokenizer crashed", "HTTP 4015"] {
            assert_eq!(classify_cron_error(message), "unknown", "{message}");
        }
        assert_eq!(classify_cron_error("Bearer token rejected"), "auth_failed");
        assert_eq!(
            classify_cron_error("rate limit exceeded (429)"),
            "rate_limited"
        );
    }

    #[test]
    fn runtime_is_fail_open_and_exports_through_injected_seam() {
        let config = json!({
            "monitoring": {
                "install_id": "test-install",
                "export": {"otlp": {"enabled": true, "endpoint": "http://127.0.0.1:4318/v1/traces"}},
                "gateway_health_export": {
                    "enabled": true,
                    "metrics_enabled": true,
                    "diagnostic_events_enabled": true
                }
            }
        });
        let emitter = Arc::new(MonitoringEmitter::new(true));
        let disabled = MonitoringRuntime::start(&config, None, &emitter);
        assert!(!disabled.enabled);
        assert_eq!(disabled.reason, "otlp_unavailable");

        let recorder = Arc::new(Recorder::default());
        let exporter: Arc<dyn OtlpExporter> = recorder.clone();
        let provider = Arc::new(|| {
            build_gateway_health_snapshot(
                &json!({"gateway_state": "running", "platforms": {"slack": {"state": "fatal"}}}),
                true,
                "coder",
                "test-install",
                "1.0",
                "manual",
            )
        });
        let mut runtime = MonitoringRuntime::start_with_snapshot(
            &config,
            Some(exporter),
            &emitter,
            Some(provider),
        );
        assert!(runtime.enabled, "{}", runtime.reason);
        assert!(emitter.flush(std::time::Duration::from_secs(2)));
        assert!(!recorder.metrics.lock().unwrap().is_empty());
        assert!(!recorder.spans.lock().unwrap().is_empty());
        assert!(!recorder.logs.lock().unwrap().is_empty());
        runtime.shutdown();
        assert!(recorder.shutdown.load(Ordering::SeqCst));
    }

    #[test]
    fn runtime_status_transition_emits_lifecycle_and_platform_events() {
        let previous =
            json!({"gateway_state": "starting", "platforms": {"slack": {"state": "connecting"}}});
        let current = json!({"gateway_state": "running", "platforms": {"slack": {"state": "fatal", "error_code": "auth failed"}}});
        let events = runtime_status_events(&previous, &current, "default", "1.0");
        let names: Vec<&str> = events
            .iter()
            .filter_map(|event| event["name"].as_str())
            .collect();
        assert!(names.contains(&"gateway.lifecycle"), "{names:?}");
        assert!(names.contains(&"platform.state_change"), "{names:?}");
        assert!(names.contains(&"platform.fatal"), "{names:?}");
        assert_eq!(events[0]["old_state"], "starting");
        assert_eq!(events[0]["new_state"], "running");
    }

    struct TestCronReader;
    impl super::super::cron_health::CronHealthReader for TestCronReader {
        fn ticker_heartbeat_age(&self) -> Result<Option<f64>, String> {
            Ok(Some(1.0))
        }
        fn ticker_success_age(&self) -> Result<Option<f64>, String> {
            Ok(Some(2.0))
        }
        fn catch_up_occurrences(&self) -> Result<u64, String> {
            Ok(3)
        }
        fn running_jobs(&self) -> Result<u64, String> {
            Ok(1)
        }
    }

    #[test]
    fn extended_snapshot_gauges_all_register_in_observable_vocabulary() {
        let mut snapshot = build_gateway_health_snapshot(
            &json!({"gateway_state": "running"}),
            true,
            "default",
            "install",
            "1.0",
            "manual",
        );
        let cron = super::super::cron_health::build_cron_health_snapshot(&TestCronReader);
        let memory = MemoryHealthStatus::default();
        extend_gateway_health_snapshot(
            &mut snapshot,
            HealthSnapshotExtras {
                memory: Some(&memory),
                cron: Some(&cron),
                background_work: 2,
                background_delegations: 1,
            },
        );
        let names: Vec<&str> = snapshot
            .metrics
            .iter()
            .map(|metric| metric.name.as_str())
            .collect();
        for required in [
            "hermes.gateway.background_work",
            "hermes.gateway.background_delegations",
            PREVIOUS_EXIT_METRIC,
            MEMORY_PRESSURE_METRIC,
            "hermes.cron.jobs.enabled",
            "hermes.cron.jobs.overdue",
            "hermes.cron.store.writable",
        ] {
            assert!(names.contains(&required), "missing {required}: {names:?}");
        }
        for name in &names {
            assert!(
                OBSERVABLE_METRIC_NAMES.contains(name),
                "{name} is not registered in OBSERVABLE_METRIC_NAMES"
            );
        }
        let background = snapshot
            .metrics
            .iter()
            .find(|metric| metric.name == "hermes.gateway.background_work")
            .unwrap();
        assert_eq!(background.value, 2.0);
        assert!(background.attributes.contains_key("service.instance.id"));
        let cron_metric = snapshot
            .metrics
            .iter()
            .find(|metric| metric.name == "hermes.cron.jobs.enabled")
            .unwrap();
        assert!(cron_metric.attributes.is_empty());
    }

    #[test]
    fn gateway_log_bridge_is_allowlisted_content_free_and_gateway_only() {
        let event = gateway_log_event(
            "hermes_agent.gateway.platforms.slack",
            "WARNING",
            "auth failed for alice@example.com Bearer top-secret-token-0123456789",
            "coder",
            "1.2.3",
        )
        .unwrap();
        assert_eq!(event["event"], "gateway_diagnostic");
        assert_eq!(event["name"], "gateway.log.warning");
        assert_eq!(event["subsystem"], "platform.slack");
        assert_eq!(event["platform"], "slack");
        assert_eq!(event["error_class"], "auth_failed");
        assert_eq!(event["error_code"], "auth_failed");
        assert_eq!(event["severity"], "warning");
        assert_eq!(event["source_logger"], json!("gateway.platforms.slack"));
        let serialized = event.to_string();
        assert!(!serialized.contains("alice@example.com"), "{serialized}");
        assert!(!serialized.contains("top-secret-token"), "{serialized}");
        assert!(event["ts_ns"].as_u64().unwrap() > 0);

        assert!(gateway_log_event("gateway.run", "INFO", "hello", "p", "1").is_none());
        assert!(gateway_log_event("cron.scheduler", "ERROR", "boom", "p", "1").is_none());
        assert!(gateway_log_event("gateway", "ERROR", "timeout", "p", "1").is_some());
    }

    #[test]
    fn periodic_exporter_exports_on_intervals_and_never_sleeps() {
        let config = json!({
            "monitoring": {
                "install_id": "test-install",
                "export": {"otlp": {"enabled": true, "endpoint": "http://127.0.0.1:4318/v1/traces"}},
                "gateway_health_export": {
                    "enabled": true,
                    "metrics_enabled": true,
                    "diagnostic_events_enabled": true,
                    "export_interval_seconds": 60,
                    "logs_export_interval_seconds": 5
                }
            }
        });
        let emitter = Arc::new(MonitoringEmitter::new(true));
        let recorder = Arc::new(Recorder::default());
        let exporter: Arc<dyn OtlpExporter> = recorder.clone();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let provider: SnapshotProvider = Arc::new(move || {
            calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            build_gateway_health_snapshot(
                &json!({"gateway_state": "running"}),
                true,
                "coder",
                "test-install",
                "1.0",
                "manual",
            )
        });
        let runtime = MonitoringRuntime::start_with_snapshot(
            &config,
            Some(exporter),
            &emitter,
            Some(provider),
        );
        // Initial snapshot exported once at start.
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mut periodic = runtime.periodic_exporter(1000.0);
        assert_eq!(periodic.next_due(), Some(1005.0));

        let before = periodic.tick(1004.9);
        assert!(!before.due.metrics && !before.due.events);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 5 s diagnostic event snapshot (no metrics yet).
        let events_only = periodic.tick(1005.0);
        assert!(!events_only.due.metrics && events_only.due.events);
        assert_eq!(events_only.metrics_exported, 0);
        assert!(events_only.events_emitted >= 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(emitter.flush(std::time::Duration::from_secs(2)));

        // 60 s metrics snapshot + events (5 s deadline re-baselined from 1005 to 1010 etc; at
        // 1060 both deadlines are due because the host did not tick in between).
        let both = periodic.tick(1060.0);
        assert!(both.due.metrics && both.due.events);
        assert!(both.metrics_exported >= 1);
        assert!(both.events_emitted >= 1);
        assert_eq!(periodic.state().metrics_interval_seconds, 60.0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);

        let idle = periodic.tick(1061.0);
        assert!(!idle.due.metrics && !idle.due.events);
        assert_eq!(idle.metrics_exported, 0);
        runtime.periodic_exporter(0.0);
    }

    #[test]
    fn periodic_state_clamps_intervals_and_handles_panicking_provider() {
        let config = json!({
            "monitoring": {
                "export": {"otlp": {"enabled": true, "endpoint": "http://127.0.0.1:1"}},
                "gateway_health_export": {
                    "enabled": true,
                    "export_interval_seconds": 1,
                    "logs_export_interval_seconds": -4
                }
            }
        });
        let state = PeriodicExportState::from_config(&config, 0.0);
        assert_eq!(state.metrics_interval_seconds, 5.0);
        assert_eq!(state.events_interval_seconds, 5.0);
        assert_eq!(state.seconds_until_next(0.0), Some(5.0));
        let disabled = json!({"monitoring": {"gateway_health_export": {
            "metrics_enabled": false,
            "diagnostic_events_enabled": false
        }}});
        let disabled_state = PeriodicExportState::from_config(&disabled, 0.0);
        assert_eq!(disabled_state.next_due(), None);

        let recorder = Arc::new(Recorder::default());
        let exporter: Arc<dyn OtlpExporter> = recorder.clone();
        let emitter = Arc::new(MonitoringEmitter::new(true));
        let provider: SnapshotProvider = Arc::new(|| panic!("snapshot exploded"));
        let runtime = MonitoringRuntime::start_with_snapshot(
            &config,
            Some(exporter),
            &emitter,
            Some(provider),
        );
        let mut periodic = runtime.periodic_exporter(0.0);
        let outcome = periodic.tick(5.0);
        assert!(outcome.due.metrics && outcome.due.events);
        // Start's initial provider panic returned the default empty snapshot; the periodic
        // provider panic also exports nothing.
        assert_eq!(outcome.metrics_exported, 0);
        assert_eq!(outcome.events_emitted, 0);
    }
}
