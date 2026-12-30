//! Agent observability: bounded monitoring emitter, redaction, typed content-free events, and an
//! injectable OTLP/metrics exporter seam (`agent/monitoring/*`).
//!
//! The port bundles no OpenTelemetry SDK. Hosts inject an [`otlp::OtlpExporter`]; without one the
//! runtime fails open with reason `otlp_unavailable`. See
//! `docs/parity/AGENT_OBSERVABILITY_PARITY.md` for scope and gaps.

pub mod cron_health;
pub mod emitter;
pub mod events;
pub mod health;
pub mod memory_health;
pub mod otlp;
pub mod otlp_http;
pub mod redaction;

pub use cron_health::{
    CATCH_UP_OCCURRENCES_METRIC, CronHealthReader, CronHealthSnapshot, EmptyCronHealthReader,
    HEARTBEAT_AGE_METRIC, JOBS_ENABLED_METRIC, JOBS_OVERDUE_METRIC, JOBS_RUNNING_METRIC,
    LAST_SUCCESS_AGE_METRIC, STORE_SKIPPED_RUNS_METRIC, STORE_WRITABLE_METRIC,
    build_cron_health_snapshot, emit_execution_state, emit_execution_state_with, job_is_overdue,
    normalize_grace_minutes, schedule_grace_seconds,
};
pub use emitter::{
    DRAIN_BATCH, EmitterStats, MAX_QUEUE, MonitoringEmitter, Subscriber, emit, get_emitter,
    reset_emitter_for_tests,
};
pub use events::{
    CRON_EXECUTION, CronExecutionEvent, GATEWAY_DIAGNOSTIC, GATEWAY_HEALTH, GatewayDiagnosticEvent,
    GatewayHealthEvent, event_kind,
};
pub use health::{
    ExporterFactory, GatewayHealthSnapshot, HealthSnapshotExtras, MIN_EXPORT_INTERVAL_SECONDS,
    MonitoringRuntime, OBSERVABLE_METRIC_NAMES, PeriodicExportDue, PeriodicExportOutcome,
    PeriodicExportState, PeriodicExporter, SnapshotProvider, build_gateway_health_snapshot,
    classify_cron_error, classify_exit_reason, classify_gateway_error, configured_exporter,
    emit_gateway_log_event, extend_gateway_health_snapshot, gateway_log_event,
    project_execution_event, runtime_status_events, source_logger_for_export, subsystem_for_logger,
};
pub use memory_health::{
    HEARTBEAT_FRESH_TTL_SECONDS, MEMORY_PRESSURE_METRIC, MEMORY_STATUS_TTL_SECONDS,
    MemoryHealthSampler, MemoryHealthStatus, PRESSURE_CRITICAL, PRESSURE_LEVELS,
    PREVIOUS_EXIT_METRIC, build_memory_health_metrics, classify_pressure, collect_memory_status,
    lifecycle_sentinel_path, loop_heartbeat_path, previous_exit_class,
};
pub use otlp::{
    DiagnosticLogStreamer, LogSignal, MetricSignal, MonitoringConfig,
    MonitoringGatewayHealthExportConfig, MonitoringOtlpConfig, OtlpExporter, OtlpStreamer,
    SpanSignal, StreamerSubscription, UnavailableExporter, allowlisted_attrs,
    diagnostic_log_attributes, diagnostic_log_signal, export_batch, export_connection,
    gateway_export_enabled, is_enabled, parse_monitoring_config, resolve_headers,
    runtime_resource_attributes, safe_instance_id, safe_resource_attributes, severity_number,
    signal_endpoint, span_attributes, span_signal, start_streaming,
};
pub use otlp_http::{DEFAULT_MAX_BATCH_SIZE, EnvProvider, OtlpHttpClient, OtlpHttpExporter};
pub use redaction::{
    EMPTY_REDACTION, REDACTION_UNAVAILABLE, redact_bounded, redact_for_export, redact_scalar,
};
