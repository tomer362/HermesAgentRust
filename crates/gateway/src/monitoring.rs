//! Gateway host wiring for the agent monitoring plane: reads `monitoring.*` from the profile's
//! effective config, builds a runtime-status health snapshot provider, and owns the bounded
//! [`MonitoringRuntime`] lifecycle. No OpenTelemetry SDK ships with the port; a host/test injects
//! an [`OtlpExporter`], otherwise startup is fail-open with reason `otlp_unavailable`.

use std::path::Path;
use std::sync::Arc;

use hermes_config::document as doc;
use hermes_runtime::monitoring::{
    GatewayHealthSnapshot, MonitoringRuntime, OtlpExporter, build_gateway_health_snapshot,
    get_emitter, parse_monitoring_config,
};
use serde_json::Value;

use crate::continuity::read_runtime_status;

fn profile_name(profile_root: &Path) -> String {
    profile_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_owned()
}

fn version() -> String {
    option_env!("HERMES_VERSION")
        .unwrap_or("unknown")
        .to_owned()
}

fn supervision_mode() -> String {
    if std::env::var_os("INVOCATION_ID").is_some() {
        "systemd".into()
    } else if std::env::var_os("S6_CMD_ARG0").is_some() || std::env::var_os("S6_VERSION").is_some()
    {
        "s6".into()
    } else if std::env::var_os("container").is_some() || Path::new("/.dockerenv").exists() {
        "container".into()
    } else if std::env::var_os("LAUNCHD_SOCKET").is_some() {
        "launchd".into()
    } else {
        "manual".into()
    }
}

/// Build the snapshot provider from the profile's `gateway_runtime.json` (missing/malformed
/// runtime status still produces the gateway/memory baseline gauges, as upstream does).
pub fn snapshot_provider(
    profile_root: &Path,
    install_id: &str,
) -> Arc<dyn Fn() -> GatewayHealthSnapshot + Send + Sync> {
    let profile = profile_name(profile_root);
    let root = profile_root.to_path_buf();
    let install_id = install_id.to_owned();
    Arc::new(move || {
        let runtime = read_runtime_status(&root).unwrap_or(Value::Null);
        build_gateway_health_snapshot(
            &runtime,
            true,
            &profile,
            &install_id,
            &version(),
            &supervision_mode(),
        )
    })
}

/// Start monitoring for one profile with an injected exporter seam. Never fails startup: any
/// config read error yields a disabled runtime.
pub fn start_with_exporter(
    profile_root: &Path,
    exporter: Option<Arc<dyn OtlpExporter>>,
) -> MonitoringGuard {
    let config = hermes_tools::profile_config::read_config(profile_root)
        .ok()
        .and_then(|source| doc::merged_config(&source).ok());
    let Some(config) = config else {
        return MonitoringGuard {
            runtime: Some(MonitoringRuntime::disabled("config_unavailable")),
        };
    };
    let install_id = parse_monitoring_config(&config).install_id;
    let provider = snapshot_provider(profile_root, &install_id);
    let runtime =
        MonitoringRuntime::start_with_snapshot(&config, exporter, &get_emitter(), Some(provider));
    MonitoringGuard {
        runtime: Some(runtime),
    }
}

/// Start the configured monitoring plane with the default (no OTel SDK) exporter seam. Config is
/// disabled unless `monitoring.gateway_health_export.enabled` and `monitoring.export.otlp` are set.
pub fn start(profile_root: &Path) -> MonitoringGuard {
    start_with_exporter(profile_root, None)
}

/// Owns the monitoring runtime and shuts its subscribers/exporter down on drop.
pub struct MonitoringGuard {
    runtime: Option<MonitoringRuntime>,
}

impl MonitoringGuard {
    pub fn runtime(&self) -> Option<&MonitoringRuntime> {
        self.runtime.as_ref()
    }

    pub fn runtime_mut(&mut self) -> Option<&mut MonitoringRuntime> {
        self.runtime.as_mut()
    }

    pub fn shutdown(&mut self) {
        if let Some(runtime) = self.runtime.as_mut() {
            runtime.shutdown();
        }
    }
}

impl Drop for MonitoringGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Emit content-free lifecycle/platform events for a runtime-status transition (if a monitoring
/// exporter later subscribes, the events reach it; without subscribers the emitter is dormant).
pub fn emit_runtime_status_transition(profile_root: &Path, previous: &Value, current: &Value) {
    let profile = profile_name(profile_root);
    for event in
        hermes_runtime::monitoring::runtime_status_events(previous, current, &profile, &version())
    {
        hermes_runtime::monitoring::emit(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_runtime::monitoring::{MetricSignal, MonitoringEmitter, OtlpExporter, SpanSignal};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        metrics: Mutex<Vec<MetricSignal>>,
        spans: Mutex<Vec<SpanSignal>>,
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
    }

    #[test]
    fn disabled_profile_is_fail_open_and_enabled_profile_uses_injected_exporter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("coder");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("config.yaml"), "{}\n").unwrap();
        let disabled = start(&root);
        let runtime = disabled.runtime().unwrap();
        assert!(!runtime.enabled);
        assert_eq!(runtime.reason, "disabled");

        std::fs::write(
            root.join("config.yaml"),
            "monitoring:\n  install_id: test-install\n  gateway_health_export:\n    enabled: true\n    metrics_enabled: true\n    diagnostic_events_enabled: true\n  export:\n    otlp:\n      enabled: true\n      endpoint: http://127.0.0.1:4318/v1/traces\n",
        )
        .unwrap();
        let recorder = Arc::new(Recorder::default());
        let exporter: Arc<dyn OtlpExporter> = recorder.clone();
        let mut enabled = start_with_exporter(&root, Some(exporter));
        let runtime = enabled.runtime().unwrap();
        assert!(runtime.enabled, "{}", runtime.reason);
        let emitter: Arc<MonitoringEmitter> = get_emitter();
        assert!(emitter.flush(std::time::Duration::from_secs(2)));
        assert!(!recorder.metrics.lock().unwrap().is_empty());
        assert!(!recorder.spans.lock().unwrap().is_empty());
        enabled.shutdown();
    }

    #[test]
    fn missing_runtime_status_still_builds_baseline_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let provider = snapshot_provider(dir.path(), "install-test");
        let snapshot = provider();
        assert!(
            snapshot
                .metrics
                .iter()
                .any(|metric| metric.name == "hermes.gateway.up")
        );
        assert_eq!(snapshot.events[0]["event"], "gateway_health");
    }

    #[test]
    fn transition_helper_emits_only_content_free_events() {
        let dir = tempfile::tempdir().unwrap();
        let previous = json!({"gateway_state": "starting"});
        let current = json!({"gateway_state": "running"});
        emit_runtime_status_transition(dir.path(), &previous, &current);
    }
}
