//! Agent observability: bounded monitoring emitter, redaction, typed content-free events, and an
//! injectable OTLP/metrics exporter seam (`agent/monitoring/*`).
//!
//! The port bundles no OpenTelemetry SDK. Hosts inject an [`otlp::OtlpExporter`]; without one the
//! runtime fails open with reason `otlp_unavailable`. See
//! `docs/parity/AGENT_OBSERVABILITY_PARITY.md` for scope and gaps.

pub mod emitter;
pub mod events;
pub mod health;
pub mod otlp;
pub mod otlp_http;
pub mod redaction;

pub use emitter::{
    DRAIN_BATCH, EmitterStats, MAX_QUEUE, MonitoringEmitter, Subscriber, emit, get_emitter,
    reset_emitter_for_tests,
};
pub use events::{
    CRON_EXECUTION, CronExecutionEvent, GATEWAY_DIAGNOSTIC, GATEWAY_HEALTH, GatewayDiagnosticEvent,
    GatewayHealthEvent, event_kind,
};
pub use health::{
    ExporterFactory, GatewayHealthSnapshot, MonitoringRuntime, build_gateway_health_snapshot,
    classify_cron_error, classify_exit_reason, classify_gateway_error, configured_exporter,
    project_execution_event, runtime_status_events, source_logger_for_export, subsystem_for_logger,
};
pub use otlp::{
    DiagnosticLogStreamer, LogSignal, MetricSignal, MonitoringConfig,
    MonitoringGatewayHealthExportConfig, MonitoringOtlpConfig, OtlpExporter, OtlpStreamer,
    SpanSignal, StreamerSubscription, UnavailableExporter, allowlisted_attrs,
    diagnostic_log_attributes, export_batch, export_connection, gateway_export_enabled, is_enabled,
    parse_monitoring_config, resolve_headers, runtime_resource_attributes, safe_instance_id,
    safe_resource_attributes, signal_endpoint, span_attributes, start_streaming,
};
pub use otlp_http::{EnvProvider, OtlpHttpClient, OtlpHttpExporter};
pub use redaction::{
    EMPTY_REDACTION, REDACTION_UNAVAILABLE, redact_bounded, redact_for_export, redact_scalar,
};
