//! OTLP/metrics exporter seam plus bounded, content-free signal mapping.
//!
//! Upstream imports the optional OpenTelemetry Python SDK lazily. The port has no OTel SDK
//! dependency: instead an injectable [`OtlpExporter`] receives already-mapped, allowlisted and
//! redacted signals. Configuration, resource attributes, header resolution, endpoint rewriting and
//! signal mapping follow `agent/monitoring/otlp_exporter.py` and
//! `agent/monitoring/gateway_health_export.py`, including fail-open streaming subscribers.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::emitter::{MonitoringEmitter, Subscriber};
use super::events::{GATEWAY_DIAGNOSTIC, event_kind};
use super::redaction::{redact_bounded, redact_for_export};

pub const RESOURCE_ATTRIBUTE_KEYS: [&str; 9] = [
    "service.name",
    "service.namespace",
    "service.version",
    "service.instance.id",
    "deployment.environment.name",
    "cloud.provider",
    "cloud.platform",
    "cloud.region",
    "telemetry.scope",
];

const SIGNAL_SUFFIXES: [&str; 2] = ["/v1/traces", "/v1/metrics"];

const KEEP_BY_KIND: [(&str, &[&str]); 3] = [
    (
        "gateway_health",
        &[
            "name",
            "gateway_state",
            "old_state",
            "new_state",
            "exit_reason",
            "restart_requested",
            "active_agents",
            "gateway_busy",
            "gateway_drainable",
            "platform_count",
            "fatal_platform_count",
            "version",
            "supervision_mode",
            "pid",
        ],
    ),
    (
        "gateway_diagnostic",
        &[
            "name",
            "subsystem",
            "error_class",
            "error_code",
            "platform",
            "old_state",
            "new_state",
            "version",
            "severity",
        ],
    ),
    (
        "cron_execution",
        &[
            "status",
            "job_key",
            "source",
            "duration_ms",
            "delivery_outcome",
            "error_class",
        ],
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitoringGatewayHealthExportConfig {
    pub enabled: bool,
    pub metrics_enabled: bool,
    pub diagnostic_events_enabled: bool,
    pub warning_error_events_enabled: bool,
    pub export_interval_seconds: i64,
    pub logs_export_interval_seconds: i64,
    pub resource_attributes: Value,
}

impl Default for MonitoringGatewayHealthExportConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            metrics_enabled: true,
            diagnostic_events_enabled: true,
            warning_error_events_enabled: true,
            export_interval_seconds: 60,
            logs_export_interval_seconds: 5,
            resource_attributes: Value::Null,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitoringOtlpConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub headers_env: Value,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitoringConfig {
    pub install_id: String,
    pub gateway_health_export: MonitoringGatewayHealthExportConfig,
    pub otlp: MonitoringOtlpConfig,
}

fn section<'a>(config: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut node = config.get("monitoring")?;
    for key in path {
        node = node.get(*key)?;
    }
    node.is_object().then_some(node)
}

pub fn parse_monitoring_config(config: &Value) -> MonitoringConfig {
    let monitoring = config.get("monitoring").cloned().unwrap_or(Value::Null);
    let install_id = monitoring
        .get("install_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let gh = section(config, &["gateway_health_export"]);
    let defaults = MonitoringGatewayHealthExportConfig::default();
    let flag = |key: &str, default: bool| {
        gh.and_then(|node| node.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(default)
    };
    let number = |key: &str, default: i64| {
        gh.and_then(|node| node.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(default)
    };
    let gateway_health_export = MonitoringGatewayHealthExportConfig {
        enabled: flag("enabled", defaults.enabled),
        metrics_enabled: flag("metrics_enabled", defaults.metrics_enabled),
        diagnostic_events_enabled: flag(
            "diagnostic_events_enabled",
            defaults.diagnostic_events_enabled,
        ),
        warning_error_events_enabled: flag(
            "warning_error_events_enabled",
            defaults.warning_error_events_enabled,
        ),
        export_interval_seconds: number(
            "export_interval_seconds",
            defaults.export_interval_seconds,
        ),
        logs_export_interval_seconds: number(
            "logs_export_interval_seconds",
            defaults.logs_export_interval_seconds,
        ),
        resource_attributes: gh
            .and_then(|node| node.get("resource_attributes"))
            .cloned()
            .unwrap_or(Value::Null),
    };
    let otlp = section(config, &["export", "otlp"]);
    let otlp = MonitoringOtlpConfig {
        enabled: otlp
            .and_then(|node| node.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        endpoint: otlp
            .and_then(|node| node.get("endpoint"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned(),
        headers_env: otlp
            .and_then(|node| node.get("headers_env"))
            .cloned()
            .unwrap_or(Value::Null),
    };
    MonitoringConfig {
        install_id,
        gateway_health_export,
        otlp,
    }
}

pub fn is_enabled(config: &Value) -> bool {
    let parsed = parse_monitoring_config(config);
    parsed.otlp.enabled && !parsed.otlp.endpoint.is_empty()
}

pub fn gateway_export_enabled(config: &Value) -> bool {
    let parsed = parse_monitoring_config(config);
    parsed.gateway_health_export.enabled && parsed.otlp.enabled && !parsed.otlp.endpoint.is_empty()
}

/// Resolve `{header_name: ENV_VAR_NAME}` at export time; missing/empty variables are skipped.
/// Header values are returned only to the exporter caller and are never logged or stored.
pub fn resolve_headers(
    headers_env: &Value,
    env: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let Some(object) = headers_env.as_object() else {
        return headers;
    };
    for (header, env_name) in object {
        let Some(env_name) = env_name.as_str() else {
            continue;
        };
        let name = header.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(value) = env(env_name).filter(|value| !value.is_empty()) {
            headers.insert(name.to_owned(), value);
        }
    }
    headers
}

/// Rewrite a traces/metrics OTLP path to `/v1/<signal>`; other paths pass through.
pub fn signal_endpoint(endpoint: &str, signal: &str) -> String {
    let target = format!("/v1/{signal}");
    for suffix in SIGNAL_SUFFIXES {
        if suffix != target && endpoint.ends_with(suffix) {
            return format!("{}{target}", &endpoint[..endpoint.len() - suffix.len()]);
        }
    }
    endpoint.to_owned()
}

/// Stable opaque instance key without exporting the source id (`sha256:<24 hex>`).
pub fn safe_instance_id(raw: &str) -> String {
    let value = if raw.trim().is_empty() {
        "unknown"
    } else {
        raw
    };
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("sha256:{hex}")
}

fn safe_resource_value() -> Option<&'static Regex> {
    static SAFE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._:/-]{1,128}$").ok());
    SAFE.as_ref()
}

/// Allowlist bounded resource labels and reject values changed by redaction.
pub fn safe_resource_attributes(raw: &Value) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let Some(object) = raw.as_object() else {
        return attrs;
    };
    let Some(safe_re) = safe_resource_value() else {
        return attrs;
    };
    for (key, value) in object {
        if !RESOURCE_ATTRIBUTE_KEYS.contains(&key.as_str()) || value.is_null() {
            continue;
        }
        let text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if key == "service.instance.id" {
            attrs.insert(key.clone(), safe_instance_id(&text));
        } else if safe_re.is_match(&text) && redact_bounded(&text, 128) == text {
            attrs.insert(key.clone(), text);
        }
    }
    attrs
}

/// Build the safe OTLP resource shared by spans, metrics and diagnostic logs.
pub fn runtime_resource_attributes(
    config: &Value,
    telemetry_scope: &str,
) -> BTreeMap<String, String> {
    let parsed = parse_monitoring_config(config);
    let mut attrs = safe_resource_attributes(&parsed.gateway_health_export.resource_attributes);
    attrs.insert("service.name".into(), "hermes-gateway".into());
    attrs.insert(
        "service.instance.id".into(),
        safe_instance_id(&parsed.install_id),
    );
    attrs.insert("telemetry.scope".into(), telemetry_scope.to_owned());
    attrs
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpanSignal {
    pub name: String,
    pub attributes: BTreeMap<String, Value>,
    /// Event timestamp in unix nanoseconds when known; exporters fall back to export time.
    pub ts_ns: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricSignal {
    pub name: String,
    pub value: f64,
    pub attributes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogSignal {
    pub severity: String,
    pub body: String,
    pub attributes: BTreeMap<String, Value>,
    /// Event timestamp in unix nanoseconds when known; exporters fall back to export time.
    pub ts_ns: Option<u64>,
    /// Instrumentation scope name: a validated source-controlled gateway logger or
    /// `hermes.gateway.diagnostics`; exporters default to the monitoring scope when absent.
    pub scope: Option<String>,
}

impl LogSignal {
    /// OTel `SeverityNumber` for this record's severity text (upstream `_severity_number`).
    pub fn severity_number(&self) -> i32 {
        severity_number(&self.severity)
    }
}

/// OTel severity numbers used by upstream `_SEVERITY_NAMES`: DEBUG=5, INFO=9, WARN=13,
/// ERROR=17, FATAL=21; unknown/missing severities default to WARN.
pub fn severity_number(severity: &str) -> i32 {
    match severity.trim().to_ascii_lowercase().as_str() {
        "critical" | "fatal" => 21,
        "error" => 17,
        "info" | "information" => 9,
        "debug" => 5,
        _ => 13,
    }
}

/// Injectable exporter seam: implementations may translate signals to OTLP/HTTP, a local sink or
/// an in-memory test double. Callers are fail-open: exporter errors never fail the gateway.
pub trait OtlpExporter: Send + Sync {
    fn export_spans(&self, spans: &[SpanSignal]) -> Result<usize, String>;
    fn export_metrics(&self, metrics: &[MetricSignal]) -> Result<usize, String>;
    fn export_logs(&self, _logs: &[LogSignal]) -> Result<usize, String> {
        Ok(0)
    }
    fn shutdown(&self) {}
}

/// Default seam when no exporter is configured/available: exports nothing and reports unavailable.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableExporter;

impl OtlpExporter for UnavailableExporter {
    fn export_spans(&self, _spans: &[SpanSignal]) -> Result<usize, String> {
        Err("OTLP exporter unavailable".to_owned())
    }

    fn export_metrics(&self, _metrics: &[MetricSignal]) -> Result<usize, String> {
        Err("OTLP exporter unavailable".to_owned())
    }
}

pub fn keep_by_kind(kind: &str) -> &'static [&'static str] {
    KEEP_BY_KIND
        .iter()
        .find(|(name, _)| *name == kind)
        .map_or(&[], |(_, keys)| keys)
}

/// `hermes.<key>` attributes for present allowlisted keys; string values are redacted and bounded.
pub fn allowlisted_attrs(event: &Value, kind: &str) -> BTreeMap<String, Value> {
    let mut attrs = BTreeMap::new();
    for column in keep_by_kind(kind) {
        if let Some(value) = event.get(*column).filter(|value| !value.is_null()) {
            let value = match value {
                Value::String(text) => Value::String(redact_bounded(text, 500)),
                other => other.clone(),
            };
            attrs.insert(format!("hermes.{column}"), value);
        }
    }
    attrs
}

/// Span attributes for a monitoring event (content-free by construction).
pub fn span_attributes(event: &Value) -> BTreeMap<String, Value> {
    let kind = event_kind(event);
    let mut attrs = BTreeMap::new();
    attrs.insert("hermes.event".into(), Value::String(kind.to_owned()));
    attrs.extend(allowlisted_attrs(event, kind));
    attrs
}

pub fn span_signal(event: &Value) -> SpanSignal {
    SpanSignal {
        name: format!("hermes.{}", event_kind(event)),
        attributes: span_attributes(event),
        ts_ns: event
            .get("ts_ns")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0),
    }
}

/// Map a batch of events to span signals. Every event yields one redacted, allowlisted signal.
pub fn map_span_batch(batch: &[Value]) -> Vec<SpanSignal> {
    batch.iter().map(span_signal).collect()
}

/// Export a batch through the injected seam. Returns the number of spans the exporter accepted.
/// Failures/panics are contained and reported as zero so the monitoring plane stays fail-open.
pub fn export_batch(exporter: &dyn OtlpExporter, batch: &[Value]) -> usize {
    let spans = map_span_batch(batch);
    if spans.is_empty() {
        return 0;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exporter.export_spans(&spans)
    })) {
        Ok(Ok(count)) => count.min(spans.len()),
        Ok(Err(_)) | Err(_) => 0,
    }
}

/// Diagnostic log attributes: same allowlist as spans; profile/install_id/ts never egress.
pub fn diagnostic_log_attributes(event: &Value) -> BTreeMap<String, Value> {
    allowlisted_attrs(event, GATEWAY_DIAGNOSTIC)
}

pub fn diagnostic_log_signal(event: &Value) -> Option<LogSignal> {
    if event_kind(event) != GATEWAY_DIAGNOSTIC {
        return None;
    }
    let severity = event
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("warning")
        .to_ascii_uppercase();
    let scope = event
        .get("source_logger")
        .and_then(Value::as_str)
        .and_then(super::health::source_logger_for_export)
        .or_else(|| Some("hermes.gateway.diagnostics".to_owned()));
    Some(LogSignal {
        severity,
        body: redact_for_export(Some("gateway diagnostic"))
            .unwrap_or_else(|| "[redaction-unavailable]".to_owned()),
        attributes: diagnostic_log_attributes(event),
        ts_ns: event
            .get("ts_ns")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0),
        scope,
    })
}

pub type EventFilter = Arc<dyn Fn(&Value) -> bool + Send + Sync>;

/// Live emitter subscriber that exports monitoring events as OTLP span signals.
pub struct OtlpStreamer {
    exporter: Arc<dyn OtlpExporter>,
    event_filter: Option<EventFilter>,
    resource: BTreeMap<String, String>,
    exported: AtomicUsize,
}

impl OtlpStreamer {
    pub fn new(exporter: Arc<dyn OtlpExporter>, resource: BTreeMap<String, String>) -> Self {
        Self {
            exporter,
            event_filter: None,
            resource,
            exported: AtomicUsize::new(0),
        }
    }

    pub fn from_config(
        config: &Value,
        exporter: Arc<dyn OtlpExporter>,
        event_filter: Option<EventFilter>,
        telemetry_scope: &str,
    ) -> Self {
        Self {
            exporter,
            event_filter,
            resource: runtime_resource_attributes(config, telemetry_scope),
            exported: AtomicUsize::new(0),
        }
    }

    pub fn resource(&self) -> &BTreeMap<String, String> {
        &self.resource
    }

    pub fn exported(&self) -> usize {
        self.exported.load(Ordering::Relaxed)
    }

    pub fn handle_batch(&self, batch: &[Value]) -> usize {
        let filtered: Vec<Value> = match &self.event_filter {
            Some(filter) => batch
                .iter()
                .filter(|event| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| filter(event)))
                        .unwrap_or(false)
                })
                .cloned()
                .collect(),
            None => batch.to_vec(),
        };
        let count = export_batch(self.exporter.as_ref(), &filtered);
        self.exported.fetch_add(count, Ordering::Relaxed);
        count
    }

    pub fn subscriber(self: &Arc<Self>) -> Subscriber {
        let streamer = Arc::clone(self);
        Arc::new(move |batch: &[Value]| {
            streamer.handle_batch(batch);
        })
    }
}

/// Subscriber that exports `gateway_diagnostic` events as OTLP log signals.
pub struct DiagnosticLogStreamer {
    exporter: Arc<dyn OtlpExporter>,
    resource: BTreeMap<String, String>,
    exported: AtomicUsize,
}

impl DiagnosticLogStreamer {
    pub fn from_config(config: &Value, exporter: Arc<dyn OtlpExporter>) -> Self {
        Self {
            exporter,
            resource: runtime_resource_attributes(config, "gateway_diagnostics"),
            exported: AtomicUsize::new(0),
        }
    }

    pub fn exported(&self) -> usize {
        self.exported.load(Ordering::Relaxed)
    }

    pub fn resource(&self) -> &BTreeMap<String, String> {
        &self.resource
    }

    pub fn handle_batch(&self, batch: &[Value]) -> usize {
        let logs: Vec<LogSignal> = batch.iter().filter_map(diagnostic_log_signal).collect();
        if logs.is_empty() {
            return 0;
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.exporter.export_logs(&logs)
        })) {
            Ok(Ok(count)) => {
                let count = count.min(logs.len());
                self.exported.fetch_add(count, Ordering::Relaxed);
                count
            }
            Ok(Err(_)) | Err(_) => 0,
        }
    }

    pub fn subscriber(self: &Arc<Self>) -> Subscriber {
        let streamer = Arc::clone(self);
        Arc::new(move |batch: &[Value]| {
            streamer.handle_batch(batch);
        })
    }
}

/// A live subscription handle for one streamer and the emitter it is attached to.
pub struct StreamerSubscription {
    emitter: Arc<MonitoringEmitter>,
    callback: Subscriber,
    pub streamer: Arc<OtlpStreamer>,
}

impl StreamerSubscription {
    pub fn attach(emitter: &Arc<MonitoringEmitter>, streamer: Arc<OtlpStreamer>) -> Self {
        let callback = streamer.subscriber();
        emitter.subscribe(Arc::clone(&callback));
        Self {
            emitter: Arc::clone(emitter),
            callback,
            streamer,
        }
    }

    pub fn unsubscribe(&self) {
        self.emitter.unsubscribe(&self.callback);
    }
}

impl Drop for StreamerSubscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

/// Attach a span streamer to the singleton if OTLP is configured and an exporter is available.
/// Fail-open: disabled or absent exporter returns `None` without raising.
pub fn start_streaming(
    config: &Value,
    exporter: Option<Arc<dyn OtlpExporter>>,
    emitter: &Arc<MonitoringEmitter>,
    event_filter: Option<EventFilter>,
) -> Option<StreamerSubscription> {
    if !is_enabled(config) {
        return None;
    }
    let exporter = exporter?;
    let streamer = Arc::new(OtlpStreamer::from_config(
        config,
        exporter,
        event_filter,
        "gateway_monitoring",
    ));
    Some(StreamerSubscription::attach(emitter, streamer))
}

/// Whether `display`-like status can report an exporter as available. The port ships no OTel SDK,
/// so this is true only when an injected exporter is supplied by the caller.
pub fn is_available(exporter: Option<&Arc<dyn OtlpExporter>>) -> bool {
    exporter.is_some()
}

/// Endpoint + resolved headers for one OTLP signal (`/v1/traces`, `/v1/metrics`, `/v1/logs`).
/// Header values are read from `env` at call time and never stored in the returned config.
pub fn export_connection(
    config: &Value,
    signal: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, BTreeMap<String, String>)> {
    let parsed = parse_monitoring_config(config);
    if !parsed.otlp.enabled || parsed.otlp.endpoint.is_empty() {
        return None;
    }
    let headers = resolve_headers(&parsed.otlp.headers_env, env);
    Some((signal_endpoint(&parsed.otlp.endpoint, signal), headers))
}

pub fn gateway_health_event_filter() -> EventFilter {
    Arc::new(|event: &Value| matches!(event_kind(event), "gateway_health" | "cron_execution"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingExporter {
        spans: Mutex<Vec<SpanSignal>>,
        metrics: Mutex<Vec<MetricSignal>>,
        logs: Mutex<Vec<LogSignal>>,
        fail: bool,
    }

    impl OtlpExporter for RecordingExporter {
        fn export_spans(&self, spans: &[SpanSignal]) -> Result<usize, String> {
            if self.fail {
                return Err("collector down".into());
            }
            self.spans.lock().unwrap().extend_from_slice(spans);
            Ok(spans.len())
        }

        fn export_metrics(&self, metrics: &[MetricSignal]) -> Result<usize, String> {
            if self.fail {
                return Err("collector down".into());
            }
            self.metrics.lock().unwrap().extend_from_slice(metrics);
            Ok(metrics.len())
        }

        fn export_logs(&self, logs: &[LogSignal]) -> Result<usize, String> {
            if self.fail {
                return Err("collector down".into());
            }
            self.logs.lock().unwrap().extend_from_slice(logs);
            Ok(logs.len())
        }
    }

    #[test]
    fn config_resolution_matches_upstream_surface() {
        let config = json!({
            "monitoring": {
                "install_id": "private-install-id",
                "export": {"otlp": {
                    "enabled": true,
                    "endpoint": "http://127.0.0.1:4318/v1/traces",
                    "headers_env": {"DD-API-KEY": "DD_KEY_ENV", "X-Missing": "NOPE_ENV"}
                }},
                "gateway_health_export": {
                    "enabled": true,
                    "metrics_enabled": false,
                    "export_interval_seconds": 10,
                    "resource_attributes": {
                        "service.name": "hermes-gateway",
                        "deployment.environment.name": "staging",
                        "user.email": "user@example.com",
                        "authorization": "Bearer top-secret-token-0123456789"
                    }
                }
            }
        });
        assert!(is_enabled(&config));
        assert!(gateway_export_enabled(&config));
        let parsed = parse_monitoring_config(&config);
        assert!(!parsed.gateway_health_export.metrics_enabled);
        assert_eq!(parsed.gateway_health_export.export_interval_seconds, 10);
        assert_eq!(
            signal_endpoint("http://127.0.0.1:4318/v1/traces", "metrics"),
            "http://127.0.0.1:4318/v1/metrics"
        );
        assert_eq!(
            signal_endpoint("http://127.0.0.1:4318/custom", "metrics"),
            "http://127.0.0.1:4318/custom"
        );
        let env = |name: &str| (name == "DD_KEY_ENV").then(|| "secret-value".to_owned());
        let headers = resolve_headers(&parsed.otlp.headers_env, &env);
        assert_eq!(
            headers.get("DD-API-KEY").map(String::as_str),
            Some("secret-value")
        );
        assert!(!headers.contains_key("X-Missing"));
        let (endpoint, headers) = export_connection(&config, "metrics", &env).unwrap();
        assert!(endpoint.ends_with("/v1/metrics"));
        assert_eq!(headers.len(), 1);

        let attrs = runtime_resource_attributes(&config, "gateway_monitoring");
        assert_eq!(attrs["service.name"], "hermes-gateway");
        assert_eq!(attrs["deployment.environment.name"], "staging");
        assert!(attrs["service.instance.id"].starts_with("sha256:"));
        assert_eq!(attrs["service.instance.id"].len(), "sha256:".len() + 24);
        assert!(!attrs["service.instance.id"].contains("private-install-id"));
        assert!(!attrs.contains_key("user.email"));
        assert!(!attrs.contains_key("authorization"));
    }

    #[test]
    fn span_attributes_are_allowlisted_and_redacted() {
        let attrs = span_attributes(&json!({
            "event": "gateway_health",
            "name": "gateway.lifecycle",
            "old_state": "starting",
            "new_state": "running",
            "active_agents": 2,
            "profile": "user@example.com",
            "install_id": "private-install-id",
            "exit_reason": "Bearer top-secret-token-0123456789 for user@example.com"
        }));
        assert_eq!(attrs["hermes.event"], json!("gateway_health"));
        assert_eq!(attrs["hermes.old_state"], json!("starting"));
        assert_eq!(attrs["hermes.new_state"], json!("running"));
        assert_eq!(attrs["hermes.active_agents"], json!(2));
        assert!(!attrs.contains_key("hermes.profile"));
        assert!(!attrs.contains_key("hermes.install_id"));
        let serialized = serde_json::to_string(&attrs).unwrap();
        assert!(!serialized.contains("top-secret-token"), "{serialized}");
        assert!(!serialized.contains("user@example.com"), "{serialized}");

        let diagnostic = diagnostic_log_attributes(&json!({
            "event": "gateway_diagnostic",
            "name": "platform.fatal",
            "subsystem": "platform.slack",
            "profile": "user@example.com",
            "error_code": "Bearer top-secret-token-0123456789",
            "custom": "must-not-egress"
        }));
        assert!(!diagnostic.contains_key("hermes.profile"));
        assert!(!diagnostic.contains_key("hermes.custom"));
        let serialized = serde_json::to_string(&diagnostic).unwrap();
        assert!(!serialized.contains("top-secret-token"), "{serialized}");
    }

    #[test]
    fn streamer_respects_filter_and_failing_exporter_never_breaks_emitter() {
        let exporter = Arc::new(RecordingExporter::default());
        let emitter = Arc::new(MonitoringEmitter::new(true));
        let streamer = Arc::new(OtlpStreamer::new(exporter.clone(), BTreeMap::new()));
        let callback = streamer.subscriber();
        emitter.subscribe(Arc::clone(&callback));
        emitter.emit(json!({"event": "gateway_health", "name": "gateway.health_snapshot"}));
        emitter.emit(json!({"event": "model_call", "provider": "anthropic"}));
        assert!(emitter.flush(std::time::Duration::from_secs(2)));
        assert_eq!(streamer.exported(), 2);
        assert_eq!(exporter.spans.lock().unwrap().len(), 2);

        let failing = Arc::new(RecordingExporter {
            fail: true,
            ..RecordingExporter::default()
        });
        let failing_streamer = Arc::new(OtlpStreamer::new(failing, BTreeMap::new()));
        let seen = Arc::new(Mutex::new(0usize));
        let seen_clone = Arc::clone(&seen);
        let good: Subscriber = Arc::new(move |batch: &[Value]| {
            *seen_clone.lock().unwrap() += batch.len();
        });
        emitter.subscribe(good);
        emitter.subscribe(failing_streamer.subscriber());
        emitter.emit(json!({"event": "gateway_health", "name": "x"}));
        assert!(emitter.flush(std::time::Duration::from_secs(2)));
        assert!(*seen.lock().unwrap() >= 1);
        assert_eq!(failing_streamer.exported(), 0);
        emitter.close();
    }

    #[test]
    fn filtered_health_streamer_only_exports_health_and_cron() {
        let exporter = Arc::new(RecordingExporter::default());
        let streamer = OtlpStreamer::from_config(
            &json!({}),
            exporter.clone(),
            Some(gateway_health_event_filter()),
            "gateway_monitoring",
        );
        let count = streamer.handle_batch(&[
            json!({"event": "gateway_health", "name": "gateway.lifecycle"}),
            json!({"event": "model_call", "provider": "anthropic"}),
            json!({"event": "cron_execution", "status": "completed", "job_key": "sha256:abc"}),
        ]);
        assert_eq!(count, 2);
        let spans = exporter.spans.lock().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name, "hermes.gateway_health");
        assert_eq!(spans[1].name, "hermes.cron_execution");
    }

    #[test]
    fn diagnostic_log_streamer_exports_only_diagnostics() {
        let exporter = Arc::new(RecordingExporter::default());
        let streamer = DiagnosticLogStreamer::from_config(&json!({}), exporter.clone());
        let count = streamer.handle_batch(&[
            json!({"event": "gateway_health", "name": "x"}),
            json!({"event": "gateway_diagnostic", "name": "platform.fatal", "subsystem": "platform.slack", "severity": "error"}),
        ]);
        assert_eq!(count, 1);
        let logs = exporter.logs.lock().unwrap();
        assert_eq!(logs[0].severity, "ERROR");
        assert_eq!(logs[0].body, "gateway diagnostic");
        assert_eq!(
            logs[0].attributes["hermes.subsystem"],
            json!("platform.slack")
        );
    }
}
