//! Built-in OTLP/HTTP JSON exporter for the gateway monitoring plane.
//!
//! Upstream ships an optional OpenTelemetry SDK (`agent/monitoring/otlp_exporter.py`). The port
//! keeps the transport injectable and small: [`OtlpHttpExporter`] maps the already allowlisted,
//! redacted signals to OTLP/HTTP JSON (`resourceSpans` / `resourceMetrics` / `resourceLogs`) and
//! posts each signal to the endpoint's `/v1/{traces,metrics,logs}` path through an injected
//! [`OtlpHttpClient`]. Header values are resolved from `headers_env` at export time and are never
//! logged or stored in the payload.
//!
//! Wire details mirrored from upstream/SDK:
//! - per-signal resources (`telemetry.scope`: `gateway_monitoring` / `gateway_health` /
//!   `gateway_diagnostics`) and instrumentation scopes (`hermes.monitoring`,
//!   `hermes.gateway.health`, `gateway.<source_logger>` or `hermes.gateway.diagnostics`);
//! - event timestamps for spans/logs, OTel severity numbers for diagnostic logs and zero
//!   trace/span ids for logs;
//! - bounded batch splitting (`DEFAULT_MAX_BATCH_SIZE = 512`, matching the SDK batch processor);
//! - a defense-in-depth redaction pass over every exported string (fail-closed).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::otlp::{
    LogSignal, MetricSignal, OtlpExporter, SpanSignal, parse_monitoring_config, resolve_headers,
    runtime_resource_attributes, severity_number, signal_endpoint,
};
use super::redaction::{REDACTION_UNAVAILABLE, redact_for_export};

/// Default max signals per OTLP request (upstream OTel SDK `BatchSpanProcessor`/
/// `BatchLogRecordProcessor` `max_export_batch_size`).
pub const DEFAULT_MAX_BATCH_SIZE: usize = 512;

/// Minimal HTTP transport seam: POST a JSON body and return the HTTP status code.
pub trait OtlpHttpClient: Send + Sync {
    fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &str,
    ) -> Result<u16, String>;
}

/// Environment lookup used to resolve `headers_env` names at export time.
pub type EnvProvider = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Live OTLP/HTTP JSON exporter. One instance covers all three signals; `endpoint` is rewritten
/// per signal with [`signal_endpoint`].
pub struct OtlpHttpExporter {
    endpoint: String,
    headers_env: Value,
    traces_resource: BTreeMap<String, String>,
    metrics_resource: BTreeMap<String, String>,
    logs_resource: BTreeMap<String, String>,
    client: Arc<dyn OtlpHttpClient>,
    env: EnvProvider,
    max_batch_size: usize,
}

impl OtlpHttpExporter {
    /// Build from config using the process environment for `headers_env`; `None` when monitoring
    /// export is disabled or has no endpoint.
    pub fn from_config(config: &Value, client: Arc<dyn OtlpHttpClient>) -> Option<Self> {
        Self::with_env(config, client, Arc::new(|name| std::env::var(name).ok()))
    }

    /// Build from config with an injected environment lookup (deterministic tests and profile
    /// env resolution).
    pub fn with_env(
        config: &Value,
        client: Arc<dyn OtlpHttpClient>,
        env: EnvProvider,
    ) -> Option<Self> {
        let parsed = parse_monitoring_config(config);
        if !parsed.otlp.enabled || parsed.otlp.endpoint.is_empty() {
            return None;
        }
        Some(Self {
            endpoint: parsed.otlp.endpoint,
            headers_env: parsed.otlp.headers_env,
            traces_resource: runtime_resource_attributes(config, "gateway_monitoring"),
            metrics_resource: runtime_resource_attributes(config, "gateway_health"),
            logs_resource: runtime_resource_attributes(config, "gateway_diagnostics"),
            client,
            env,
            max_batch_size: DEFAULT_MAX_BATCH_SIZE,
        })
    }

    /// Override the per-request batch size (bounded to at least 1). Useful for deterministic
    /// batching tests and hosts that want smaller requests.
    pub fn with_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = max_batch_size.max(1);
        self
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn signal_url(&self, signal: &str) -> String {
        signal_endpoint(&self.endpoint, signal)
    }

    fn send(&self, signal: &str, body: Value) -> Result<(), String> {
        let url = self.signal_url(signal);
        let headers = resolve_headers(&self.headers_env, &*self.env);
        let body = serde_json::to_string(&body).map_err(|error| error.to_string())?;
        let status = self.client.post_json(&url, &headers, &body)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(format!("OTLP {signal} export failed: HTTP {status}"))
        }
    }
}

impl OtlpExporter for OtlpHttpExporter {
    fn export_spans(&self, spans: &[SpanSignal]) -> Result<usize, String> {
        if spans.is_empty() {
            return Ok(0);
        }
        let mut accepted = 0;
        for chunk in spans.chunks(self.max_batch_size) {
            self.send("traces", spans_payload(&self.traces_resource, chunk))?;
            accepted += chunk.len();
        }
        Ok(accepted)
    }

    fn export_metrics(&self, metrics: &[MetricSignal]) -> Result<usize, String> {
        if metrics.is_empty() {
            return Ok(0);
        }
        let mut accepted = 0;
        for chunk in metrics.chunks(self.max_batch_size) {
            self.send("metrics", metrics_payload(&self.metrics_resource, chunk))?;
            accepted += chunk.len();
        }
        Ok(accepted)
    }

    fn export_logs(&self, logs: &[LogSignal]) -> Result<usize, String> {
        if logs.is_empty() {
            return Ok(0);
        }
        let mut accepted = 0;
        for chunk in logs.chunks(self.max_batch_size) {
            self.send("logs", logs_payload(&self.logs_resource, chunk))?;
            accepted += chunk.len();
        }
        Ok(accepted)
    }
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
        })
}

fn redact_string(text: &str) -> String {
    redact_for_export(Some(text)).unwrap_or_else(|| REDACTION_UNAVAILABLE.to_owned())
}

fn resource_json(resource: &BTreeMap<String, String>) -> Value {
    let attributes: Vec<Value> = resource
        .iter()
        .map(|(key, value)| json!({"key": key, "value": {"stringValue": redact_string(value)}}))
        .collect();
    json!({"attributes": attributes})
}

fn otlp_value(value: &Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::Bool(flag) => Some(json!({"boolValue": flag})),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(json!({"intValue": integer.to_string()}))
            } else {
                number.as_f64().map(|float| json!({"doubleValue": float}))
            }
        }
        Value::String(text) => Some(json!({"stringValue": redact_string(text)})),
        Value::Array(items) => Some(json!({
            "arrayValue": {
                "values": items.iter().filter_map(otlp_value).collect::<Vec<_>>()
            }
        })),
        Value::Object(_) => Some(json!({"stringValue": redact_string(&value.to_string())})),
    }
}

fn value_attributes(attributes: &BTreeMap<String, Value>) -> Vec<Value> {
    attributes
        .iter()
        .filter_map(|(key, value)| {
            otlp_value(value).map(|encoded| json!({"key": key, "value": encoded}))
        })
        .collect()
}

fn string_attributes(attributes: &BTreeMap<String, String>) -> Vec<Value> {
    attributes
        .iter()
        .map(|(key, value)| json!({"key": key, "value": {"stringValue": redact_string(value)}}))
        .collect()
}

fn scope_json(name: &str) -> Value {
    json!({"name": name})
}

fn deterministic_ids(span: &SpanSignal, timestamp: u64) -> (String, String) {
    let mut hasher = Sha256::new();
    hasher.update(span.name.as_bytes());
    hasher.update(
        serde_json::to_string(&span.attributes)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update(timestamp.to_le_bytes());
    let digest = hasher.finalize();
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    (hex(&digest[..16]), hex(&digest[16..24]))
}

pub fn spans_payload(resource: &BTreeMap<String, String>, spans: &[SpanSignal]) -> Value {
    let batch_timestamp = now_ns();
    let encoded: Vec<Value> = spans
        .iter()
        .map(|span| {
            let timestamp = span
                .ts_ns
                .filter(|value| *value > 0)
                .unwrap_or(batch_timestamp);
            let (trace_id, span_id) = deterministic_ids(span, timestamp);
            json!({
                "traceId": trace_id,
                "spanId": span_id,
                "name": redact_string(&span.name),
                "kind": 1,
                "startTimeUnixNano": timestamp.to_string(),
                "endTimeUnixNano": timestamp.to_string(),
                "attributes": value_attributes(&span.attributes),
            })
        })
        .collect();
    json!({
        "resourceSpans": [{
            "resource": resource_json(resource),
            "scopeSpans": [{
                "scope": scope_json("hermes.monitoring"),
                "spans": encoded,
            }],
        }]
    })
}

pub fn metrics_payload(resource: &BTreeMap<String, String>, metrics: &[MetricSignal]) -> Value {
    let timestamp = now_ns();
    let encoded: Vec<Value> = metrics
        .iter()
        .map(|metric| {
            json!({
                "name": metric.name,
                "gauge": {
                    "dataPoints": [{
                        "asDouble": metric.value,
                        "timeUnixNano": timestamp.to_string(),
                        "attributes": string_attributes(&metric.attributes),
                    }],
                },
            })
        })
        .collect();
    json!({
        "resourceMetrics": [{
            "resource": resource_json(resource),
            "scopeMetrics": [{
                "scope": scope_json("hermes.gateway.health"),
                "metrics": encoded,
            }],
        }]
    })
}

fn log_scope(log: &LogSignal) -> &str {
    log.scope
        .as_deref()
        .filter(|scope| !scope.is_empty())
        .unwrap_or("hermes.gateway.diagnostics")
}

/// Group logs by instrumentation scope while preserving first-seen scope order and record order.
pub fn logs_payload(resource: &BTreeMap<String, String>, logs: &[LogSignal]) -> Value {
    let batch_timestamp = now_ns();
    let mut scopes: Vec<(String, Vec<Value>)> = Vec::new();
    for log in logs {
        let timestamp = log
            .ts_ns
            .filter(|value| *value > 0)
            .unwrap_or(batch_timestamp);
        let record = json!({
            "timeUnixNano": timestamp.to_string(),
            "severityText": log.severity.to_ascii_uppercase(),
            "severityNumber": severity_number(&log.severity),
            "body": {"stringValue": redact_string(&log.body)},
            "attributes": value_attributes(&log.attributes),
            "traceId": "0".repeat(32),
            "spanId": "0".repeat(16),
            "flags": 0,
        });
        let scope = log_scope(log).to_owned();
        if let Some((_, records)) = scopes.iter_mut().find(|(name, _)| *name == scope) {
            records.push(record);
        } else {
            scopes.push((scope, vec![record]));
        }
    }
    let scope_logs: Vec<Value> = scopes
        .into_iter()
        .map(|(scope, records)| {
            json!({
                "scope": scope_json(&scope),
                "logRecords": records,
            })
        })
        .collect();
    json!({
        "resourceLogs": [{
            "resource": resource_json(resource),
            "scopeLogs": scope_logs,
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    type RecordedRequest = (String, BTreeMap<String, String>, String);

    #[derive(Default)]
    struct RecordingClient {
        requests: Mutex<Vec<RecordedRequest>>,
        status: Mutex<u16>,
    }

    impl RecordingClient {
        fn with_status(status: u16) -> Self {
            let client = Self::default();
            *client.status.lock().unwrap() = status;
            client
        }
    }

    impl OtlpHttpClient for RecordingClient {
        fn post_json(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            body: &str,
        ) -> Result<u16, String> {
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.clone(), body.to_owned()));
            let status = *self.status.lock().unwrap();
            Ok(if status == 0 { 200 } else { status })
        }
    }

    fn config() -> Value {
        json!({
            "monitoring": {
                "install_id": "private-install-id",
                "gateway_health_export": {
                    "enabled": true,
                    "resource_attributes": {
                        "service.name": "hermes-gateway",
                        "deployment.environment.name": "staging",
                        "user.email": "user@example.com"
                    }
                },
                "export": {"otlp": {
                    "enabled": true,
                    "endpoint": "http://127.0.0.1:4318/v1/traces",
                    "headers_env": {
                        "DD-API-KEY": "DD_KEY_ENV",
                        "X-Missing": "MISSING_ENV"
                    }
                }}
            }
        })
    }

    fn span(name: &str) -> SpanSignal {
        SpanSignal {
            name: name.to_owned(),
            attributes: BTreeMap::from([(
                "hermes.gateway_state".to_owned(),
                Value::String("running".to_owned()),
            )]),
            ts_ns: None,
        }
    }

    #[test]
    fn exporter_posts_each_signal_to_its_endpoint_with_resolved_headers() {
        let client = Arc::new(RecordingClient::default());
        let env =
            Arc::new(|name: &str| (name == "DD_KEY_ENV").then(|| "super-secret-token".to_owned()));
        let exporter = OtlpHttpExporter::with_env(&config(), client.clone(), env).unwrap();
        assert_eq!(exporter.endpoint(), "http://127.0.0.1:4318/v1/traces");

        let spans = vec![span("gateway.health")];
        let metrics = vec![MetricSignal {
            name: "hermes.gateway.up".to_owned(),
            value: 1.0,
            attributes: BTreeMap::from([("profile".to_owned(), "coder".to_owned())]),
        }];
        let logs = vec![LogSignal {
            severity: "WARN".to_owned(),
            body: "gateway diagnostic".to_owned(),
            attributes: BTreeMap::from([(
                "hermes.subsystem".to_owned(),
                Value::String("gateway".to_owned()),
            )]),
            ts_ns: Some(1_700_000_000_000_000_000),
            scope: Some("gateway.platforms.slack".to_owned()),
        }];
        assert_eq!(exporter.export_spans(&spans).unwrap(), 1);
        assert_eq!(exporter.export_metrics(&metrics).unwrap(), 1);
        assert_eq!(exporter.export_logs(&logs).unwrap(), 1);

        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].0, "http://127.0.0.1:4318/v1/traces");
        assert_eq!(requests[1].0, "http://127.0.0.1:4318/v1/metrics");
        assert_eq!(requests[2].0, "http://127.0.0.1:4318/v1/logs");
        for (_, headers, body) in requests.iter() {
            assert_eq!(
                headers.get("DD-API-KEY").map(String::as_str),
                Some("super-secret-token")
            );
            assert!(!headers.contains_key("X-Missing"));
            assert!(!body.contains("super-secret-token"), "{body}");
            assert!(!body.contains("private-install-id"), "{body}");
            assert!(body.contains("service.instance.id"), "{body}");
            assert!(body.contains("sha256:"), "{body}");
            assert!(!body.contains("user.email"), "{body}");
            assert!(body.contains("deployment.environment.name"), "{body}");
        }
        let traces: Value = serde_json::from_str(&requests[0].2).unwrap();
        assert_eq!(
            traces["resourceSpans"][0]["resource"]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["key"] == "telemetry.scope")
                .unwrap()["value"]["stringValue"],
            "gateway_monitoring"
        );
        assert_eq!(
            traces["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"],
            "hermes.monitoring"
        );
        let span = &traces["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "gateway.health");
        assert_eq!(span["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(span["spanId"].as_str().unwrap().len(), 16);
        assert_eq!(span["attributes"][0]["key"], "hermes.gateway_state");
        assert_eq!(span["attributes"][0]["value"]["stringValue"], "running");

        let metrics_json: Value = serde_json::from_str(&requests[1].2).unwrap();
        assert_eq!(
            metrics_json["resourceMetrics"][0]["resource"]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["key"] == "telemetry.scope")
                .unwrap()["value"]["stringValue"],
            "gateway_health"
        );
        assert_eq!(
            metrics_json["resourceMetrics"][0]["scopeMetrics"][0]["scope"]["name"],
            "hermes.gateway.health"
        );
        let metric = &metrics_json["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert_eq!(metric["name"], "hermes.gateway.up");
        assert_eq!(metric["gauge"]["dataPoints"][0]["asDouble"], 1.0);
        assert_eq!(
            metric["gauge"]["dataPoints"][0]["attributes"][0]["value"]["stringValue"],
            "coder"
        );

        let logs_json: Value = serde_json::from_str(&requests[2].2).unwrap();
        assert_eq!(
            logs_json["resourceLogs"][0]["resource"]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["key"] == "telemetry.scope")
                .unwrap()["value"]["stringValue"],
            "gateway_diagnostics"
        );
        let scope_logs = &logs_json["resourceLogs"][0]["scopeLogs"][0];
        assert_eq!(scope_logs["scope"]["name"], "gateway.platforms.slack");
        let log = &scope_logs["logRecords"][0];
        assert_eq!(log["severityText"], "WARN");
        assert_eq!(log["severityNumber"], 13);
        assert_eq!(log["timeUnixNano"], "1700000000000000000");
        assert_eq!(log["body"]["stringValue"], "gateway diagnostic");
        assert_eq!(log["traceId"], "0".repeat(32));
        assert_eq!(log["spanId"], "0".repeat(16));
        assert_eq!(log["flags"], 0);
    }

    #[test]
    fn headers_are_resolved_at_export_time_and_failures_are_reported() {
        let client = Arc::new(RecordingClient::default());
        let rotated = Arc::new(AtomicBool::new(false));
        let flag = rotated.clone();
        let env = Arc::new(move |name: &str| {
            (name == "DD_KEY_ENV").then(|| {
                if flag.load(Ordering::SeqCst) {
                    "new-token".to_owned()
                } else {
                    "old-token".to_owned()
                }
            })
        });
        let exporter = OtlpHttpExporter::with_env(&config(), client.clone(), env).unwrap();
        let spans = vec![span("one")];
        exporter.export_spans(&spans).unwrap();
        rotated.store(true, Ordering::SeqCst);
        exporter.export_spans(&spans).unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(
            requests[0].1.get("DD-API-KEY").map(String::as_str),
            Some("old-token")
        );
        assert_eq!(
            requests[1].1.get("DD-API-KEY").map(String::as_str),
            Some("new-token")
        );
        drop(requests);

        let failing = Arc::new(RecordingClient::with_status(503));
        let exporter =
            OtlpHttpExporter::with_env(&config(), failing.clone(), Arc::new(|_| None)).unwrap();
        let error = exporter
            .export_metrics(&[MetricSignal {
                name: "m".to_owned(),
                value: 1.0,
                attributes: BTreeMap::new(),
            }])
            .unwrap_err();
        assert!(error.contains("HTTP 503"), "{error}");
        // Empty batches never hit the network.
        assert_eq!(exporter.export_logs(&[]).unwrap(), 0);
        assert_eq!(failing.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn disabled_or_endpointless_config_builds_no_exporter() {
        let client = Arc::new(RecordingClient::default());
        let disabled = json!({"monitoring": {"export": {"otlp": {"enabled": false}}}});
        assert!(OtlpHttpExporter::from_config(&disabled, client.clone()).is_none());
        let missing = json!({"monitoring": {"export": {"otlp": {"enabled": true}}}});
        assert!(OtlpHttpExporter::from_config(&missing, client.clone()).is_none());
        let enabled = json!({"monitoring": {"export": {"otlp": {
            "enabled": true, "endpoint": "http://127.0.0.1:4318"
        }}}});
        let exporter = OtlpHttpExporter::from_config(&enabled, client).unwrap();
        // Upstream `_signal_endpoint`: only the traces/metrics suffixes are rewritten; other
        // paths pass through unchanged.
        assert_eq!(exporter.signal_url("metrics"), "http://127.0.0.1:4318");
        assert_eq!(exporter.signal_url("logs"), "http://127.0.0.1:4318");
    }

    #[test]
    fn large_batches_split_into_bounded_requests() {
        let client = Arc::new(RecordingClient::default());
        let exporter = OtlpHttpExporter::with_env(&config(), client.clone(), Arc::new(|_| None))
            .unwrap()
            .with_batch_size(2);
        let spans: Vec<SpanSignal> = (0..5).map(|index| span(&format!("s{index}"))).collect();
        assert_eq!(exporter.export_spans(&spans).unwrap(), 5);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for (_, _, body) in requests.iter() {
            let parsed: Value = serde_json::from_str(body).unwrap();
            let batch = parsed["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap();
            assert!(batch.len() <= 2, "{batch:?}");
        }
    }

    #[test]
    fn exporter_redacts_strings_and_groups_log_scopes() {
        let client = Arc::new(RecordingClient::default());
        let exporter =
            OtlpHttpExporter::with_env(&config(), client.clone(), Arc::new(|_| None)).unwrap();
        let secret = "Bearer top-secret-token-0123456789";
        let spans = vec![SpanSignal {
            name: "hermes.test".to_owned(),
            attributes: BTreeMap::from([(
                "hermes.error".to_owned(),
                Value::String(format!("{secret} for alice@example.com")),
            )]),
            ts_ns: Some(42),
        }];
        exporter.export_spans(&spans).unwrap();
        let logs = vec![
            LogSignal {
                severity: "ERROR".to_owned(),
                body: format!("failed with {secret}"),
                attributes: BTreeMap::from([(
                    "hermes.note".to_owned(),
                    Value::String("alice@example.com".to_owned()),
                )]),
                ts_ns: Some(99),
                scope: Some("gateway.platforms.telegram".to_owned()),
            },
            LogSignal {
                severity: "WARNING".to_owned(),
                body: "second".to_owned(),
                attributes: BTreeMap::new(),
                ts_ns: None,
                scope: None,
            },
            LogSignal {
                severity: "WARNING".to_owned(),
                body: "third".to_owned(),
                attributes: BTreeMap::new(),
                ts_ns: None,
                scope: Some("gateway.platforms.telegram".to_owned()),
            },
        ];
        exporter.export_logs(&logs).unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (_, _, body) in requests.iter() {
            assert!(!body.contains("top-secret-token"), "{body}");
            assert!(!body.contains("alice@example.com"), "{body}");
        }
        let logs_json: Value = serde_json::from_str(&requests[1].2).unwrap();
        let scopes = logs_json["resourceLogs"][0]["scopeLogs"]
            .as_array()
            .unwrap();
        assert_eq!(scopes.len(), 2);
        assert_eq!(scopes[0]["scope"]["name"], "gateway.platforms.telegram");
        assert_eq!(scopes[0]["logRecords"].as_array().unwrap().len(), 2);
        assert_eq!(scopes[1]["scope"]["name"], "hermes.gateway.diagnostics");
        assert_eq!(scopes[1]["logRecords"].as_array().unwrap().len(), 1);
        assert_eq!(scopes[0]["logRecords"][0]["severityNumber"], 17);
        assert_eq!(scopes[0]["logRecords"][0]["timeUnixNano"], "99");
        assert_eq!(
            scopes[0]["logRecords"][0]["body"]["stringValue"],
            "failed with Bearer [redacted]"
        );
    }
}
