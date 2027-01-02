//! Gateway host wiring for the agent monitoring plane: reads `monitoring.*` from the profile's
//! effective config, builds a runtime-status health snapshot provider, and owns the bounded
//! [`MonitoringRuntime`] lifecycle. When monitoring export is configured with an OTLP endpoint the
//! host builds the built-in OTLP/HTTP JSON exporter (headers resolved at export time from the
//! profile environment); tests may inject an [`OtlpExporter`] instead. Fail-open throughout.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, Local};
use hermes_config::document as doc;
use hermes_runtime::cron_store_health::{self, StoreDegraded};
use hermes_runtime::monitoring::{
    CronHealthReader, HealthSnapshotExtras, MemoryHealthSampler, MonitoringRuntime, OtlpExporter,
    OtlpHttpClient, OtlpHttpExporter, PeriodicExporter, SnapshotProvider,
    build_cron_health_snapshot, build_gateway_health_snapshot, extend_gateway_health_snapshot,
    get_emitter, parse_monitoring_config,
};
use serde_json::Value;

use crate::continuity::read_runtime_status;

/// Blocking adapter for the built-in OTLP/HTTP exporter. `reqwest::blocking` is run on a dedicated
/// OS thread so an export triggered from the async gateway runtime never blocks/panics on the
/// current-thread runtime drop rules.
struct ReqwestOtlpHttpClient {
    timeout: Duration,
}

impl OtlpHttpClient for ReqwestOtlpHttpClient {
    fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &str,
    ) -> Result<u16, String> {
        let url = url.to_owned();
        let headers = headers.clone();
        let body = body.to_owned();
        let timeout = self.timeout;
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(timeout)
                .build()
                .map_err(|error| error.to_string())?;
            let mut request = client
                .post(&url)
                .header("content-type", "application/json")
                .body(body);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let response = request.send().map_err(|error| error.to_string())?;
            Ok(response.status().as_u16())
        })
        .join()
        .map_err(|_| "OTLP HTTP worker panicked".to_owned())?
    }
}

/// Build the built-in OTLP/HTTP exporter from the parsed monitoring config. `headers_env` names
/// are resolved through the profile's env layers (and process env) at each export, never stored.
pub fn live_exporter(profile_root: &Path, config: &Value) -> Option<Arc<dyn OtlpExporter>> {
    let profile_env = hermes_config::credentials::ProfileEnv::load(profile_root);
    let env = Arc::new(move |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok()));
    let client = Arc::new(ReqwestOtlpHttpClient {
        timeout: Duration::from_secs(5),
    });
    OtlpHttpExporter::with_env(config, client, env)
        .map(|exporter| Arc::new(exporter) as Arc<dyn OtlpExporter>)
}

fn profile_name(profile_root: &Path) -> String {
    profile_root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_owned()
}

fn version() -> String {
    crate::VERSION.to_owned()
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

fn epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn read_cron_jobs(root: &Path) -> Result<Vec<Value>, String> {
    let path = root.join("cron").join("jobs.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let value: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|error| error.to_string())?;
    match value {
        Value::Array(jobs) => Ok(jobs),
        Value::Object(mut object) => match object.remove("jobs") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(jobs)) => Ok(jobs),
            Some(Value::Object(entries)) => Ok(entries
                .into_iter()
                .filter_map(|(key, mut value)| {
                    let object = value.as_object_mut()?;
                    if object.get("id").is_none_or(Value::is_null) {
                        object.insert("id".into(), Value::String(key));
                    }
                    Some(value)
                })
                .collect()),
            Some(_) => Err("cron jobs field must be an array".to_owned()),
        },
        _ => Err("cron jobs file must contain an object or array".to_owned()),
    }
}

/// Production cron health reader for one profile root: ticker liveness markers, jobs store,
/// durable execution ledger and process-wide degraded-store records.
struct ProfileCronHealthReader {
    root: PathBuf,
}

impl CronHealthReader for ProfileCronHealthReader {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }

    fn ticker_heartbeat_age(&self) -> Result<Option<f64>, String> {
        Ok(crate::cron_ticker::ticker_heartbeat_age(
            &self.root,
            epoch_secs(),
        ))
    }

    fn ticker_success_age(&self) -> Result<Option<f64>, String> {
        Ok(crate::cron_ticker::ticker_success_age(
            &self.root,
            epoch_secs(),
        ))
    }

    fn catch_up_occurrences(&self) -> Result<u64, String> {
        let path = self.root.join("cron").join("catch_up_occurrences");
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(_) => return Ok(0),
        };
        Ok(raw
            .trim_start_matches('\u{feff}')
            .trim()
            .parse::<i64>()
            .ok()
            .map_or(0, |value| value.max(0) as u64))
    }

    fn jobs(&self) -> Result<Vec<Value>, String> {
        read_cron_jobs(&self.root)
    }

    fn running_jobs(&self) -> Result<u64, String> {
        if !self.root.join("cron").join("executions.db").is_file() {
            return Ok(0);
        }
        let executions = hermes_sqlite::CronExecutions::open(self.root.clone())
            .map_err(|error| error.to_string())?;
        let rows = executions.inflight().map_err(|error| error.to_string())?;
        Ok(rows.len() as u64)
    }

    fn degraded_stores(&self) -> Result<Vec<StoreDegraded>, String> {
        Ok(cron_store_health::degraded_records())
    }
}

/// Optional injectable background-work counter `(background_work, background_delegations)`
/// matching upstream's async-delegation/process-registry count pair.
pub type BackgroundCounts = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;

/// Build the snapshot provider from the profile's `gateway_runtime.json` (missing/malformed
/// runtime status still produces the gateway baseline gauges), appended memory, cron and
/// background gauges as upstream `_read_runtime_snapshot` does.
pub fn snapshot_provider(profile_root: &Path, install_id: &str) -> SnapshotProvider {
    snapshot_provider_with_background(profile_root, install_id, None)
}

/// Snapshot provider with an injected background-work counter (hosts/tests).
pub fn snapshot_provider_with_background(
    profile_root: &Path,
    install_id: &str,
    background: Option<BackgroundCounts>,
) -> SnapshotProvider {
    let profile = profile_name(profile_root);
    let root = profile_root.to_path_buf();
    let install_id = install_id.to_owned();
    let sampler = Arc::new(MemoryHealthSampler::new());
    Arc::new(move || {
        let runtime = read_runtime_status(&root).unwrap_or(Value::Null);
        let mut snapshot = build_gateway_health_snapshot(
            &runtime,
            true,
            &profile,
            &install_id,
            &version(),
            &supervision_mode(),
        );
        let memory = sampler.collect_now(&root);
        let cron = build_cron_health_snapshot(&ProfileCronHealthReader { root: root.clone() });
        let (background_work, background_delegations) = match &background {
            Some(counts) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| counts()))
                .unwrap_or((0, 0)),
            None => (0, 0),
        };
        extend_gateway_health_snapshot(
            &mut snapshot,
            HealthSnapshotExtras {
                memory: Some(&memory),
                cron: Some(&cron),
                background_work,
                background_delegations,
            },
        );
        snapshot
    })
}

struct PeriodicWorker {
    stop: Arc<(Mutex<bool>, Condvar)>,
    done: mpsc::Receiver<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PeriodicWorker {
    fn spawn(mut exporter: PeriodicExporter) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let (sender, receiver) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("hermes-gateway-monitoring-periodic".to_owned())
            .spawn(move || {
                loop {
                    let now = epoch_secs();
                    let wait = exporter
                        .seconds_until_next(now)
                        .unwrap_or(5.0)
                        .clamp(0.01, 60.0);
                    let (lock, condvar) = &*thread_stop;
                    let guard = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (guard, _) = condvar
                        .wait_timeout_while(guard, Duration::from_secs_f64(wait), |stopped| {
                            !*stopped
                        })
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let stopped = *guard;
                    drop(guard);
                    if stopped {
                        break;
                    }
                    let _ = exporter.tick(epoch_secs());
                }
                let _ = sender.send(());
            })
            .ok();
        Self {
            stop,
            done: receiver,
            handle,
        }
    }

    fn shutdown(mut self) {
        {
            let (lock, condvar) = &*self.stop;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            condvar.notify_all();
        }
        // Bounded wait: a network export already in flight has its own 5 s request timeout; this
        // worker never blocks gateway teardown past 2 s (detach if still finishing).
        if self.done.recv_timeout(Duration::from_secs(2)).is_ok()
            && let Some(handle) = self.handle.take()
        {
            let _ = handle.join();
        }
    }
}

/// Start monitoring for one profile with an optional injected exporter. Never fails startup: any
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
            periodic: None,
        };
    };
    let exporter = exporter.or_else(|| live_exporter(profile_root, &config));
    let install_id = parse_monitoring_config(&config).install_id;
    let provider = snapshot_provider(profile_root, &install_id);
    let runtime =
        MonitoringRuntime::start_with_snapshot(&config, exporter, &get_emitter(), Some(provider));
    let periodic =
        if runtime.enabled && (runtime.metrics_enabled || runtime.diagnostic_events_enabled) {
            let now = epoch_secs();
            let exporter = runtime.periodic_exporter(now);
            exporter
                .next_due()
                .is_some()
                .then(|| PeriodicWorker::spawn(exporter))
        } else {
            None
        };
    MonitoringGuard {
        runtime: Some(runtime),
        periodic,
    }
}

/// Start the configured monitoring plane, building the built-in OTLP/HTTP JSON exporter when
/// `monitoring.gateway_health_export.enabled` and `monitoring.export.otlp` are configured.
pub fn start(profile_root: &Path) -> MonitoringGuard {
    start_with_exporter(profile_root, None)
}

/// Owns the monitoring runtime and periodic driver and shuts both down on drop.
pub struct MonitoringGuard {
    runtime: Option<MonitoringRuntime>,
    periodic: Option<PeriodicWorker>,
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
        if let Some(periodic) = self.periodic.take() {
            periodic.shutdown();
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

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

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
        let _guard = test_lock();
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
        assert!(emitter.flush(std::time::Duration::from_secs(15)));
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

    fn read_request(stream: &mut std::net::TcpStream) -> (String, String, String) {
        use std::io::{Read, Write};
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(15)));
        let mut raw = Vec::new();
        let mut buffer = [0u8; 4096];
        let header_end = loop {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0, "connection closed before headers");
            raw.extend_from_slice(&buffer[..count]);
            if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            let count = stream.read(&mut buffer).unwrap();
            assert!(count > 0, "connection closed before body");
            raw.extend_from_slice(&buffer[..count]);
        }
        let body =
            String::from_utf8_lossy(&raw[header_end..header_end + content_length]).into_owned();
        let path = headers
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_owned();
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let _ = stream.flush();
        (path, headers, body)
    }

    #[test]
    fn configured_live_exporter_posts_metrics_and_traces_to_loopback() {
        let _guard = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("coder");
        std::fs::create_dir_all(&root).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, receiver) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut seen_paths = Vec::new();
            for _ in 0..8 {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                seen_paths.push(request.0.clone());
                sender.send(request).unwrap();
                if seen_paths.iter().any(|path| path == "/v1/metrics")
                    && seen_paths.iter().any(|path| path == "/v1/traces")
                {
                    break;
                }
            }
        });
        std::fs::write(
            root.join(".env"),
            "HERMES_TEST_OTLP_TOKEN=loopback-secret-token\n",
        )
        .unwrap();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "monitoring:\n  install_id: install-loopback\n  gateway_health_export:\n    enabled: true\n    metrics_enabled: true\n    diagnostic_events_enabled: true\n  export:\n    otlp:\n      enabled: true\n      endpoint: http://127.0.0.1:{port}/v1/traces\n      headers_env:\n        X-Test-Token: HERMES_TEST_OTLP_TOKEN\n"
            ),
        )
        .unwrap();

        let mut guard = start(&root);
        let runtime = guard.runtime().unwrap();
        assert!(runtime.enabled, "{}", runtime.reason);
        let emitter: Arc<MonitoringEmitter> = get_emitter();
        assert!(emitter.flush(std::time::Duration::from_secs(15)));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut requests = Vec::new();
        while std::time::Instant::now() < deadline {
            let request = receiver
                .recv_timeout(std::time::Duration::from_secs(15))
                .expect("OTLP request");
            requests.push(request);
            if requests.iter().any(|(path, _, _)| path == "/v1/metrics")
                && requests.iter().any(|(path, _, _)| path == "/v1/traces")
            {
                break;
            }
        }
        requests.retain(|(path, _, _)| path == "/v1/metrics" || path == "/v1/traces");
        requests.sort_by(|left, right| left.0.cmp(&right.0));
        let paths: Vec<&str> = requests.iter().map(|(path, _, _)| path.as_str()).collect();
        assert_eq!(paths, vec!["/v1/metrics", "/v1/traces"]);
        for (_, headers, body) in &requests {
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("x-test-token: loopback-secret-token"),
                "{headers}"
            );
            assert!(!body.contains("loopback-secret-token"), "{body}");
            assert!(!body.contains("install-loopback"), "{body}");
        }
        assert!(
            requests[0].2.contains("hermes.gateway.up"),
            "{}",
            requests[0].2
        );
        assert!(
            requests[0].2.contains("hermes.gateway.health")
                && requests[0].2.contains("hermes.gateway.up")
                && requests[0].2.contains("hermes.gateway.memory_pressure"),
            "{}",
            requests[0].2
        );
        assert!(
            requests[1].2.contains("resourceSpans")
                && requests[1].2.contains("hermes.monitoring")
                && requests[1].2.contains("gateway_health"),
            "{}",
            requests[1].2
        );
        guard.shutdown();
        server.join().unwrap();
    }

    #[test]
    fn snapshot_provider_appends_cron_memory_and_background_gauges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profiles").join("coder");
        std::fs::create_dir_all(root.join("cron")).unwrap();
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(
            root.join("cron/jobs.json"),
            json!({"jobs": [
                {"id": "due", "enabled": true, "schedule": {"kind": "interval", "minutes": 1}, "next_run_at": "2020-01-01T00:00:00Z"},
                {"id": "off", "enabled": false, "schedule": {"kind": "interval", "minutes": 1}, "next_run_at": "2020-01-01T00:00:00Z"}
            ]})
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("state/gateway.lifecycle.json"),
            json!({"phase": "running", "pid": 1, "started_at": "2026-01-01T00:00:00Z", "prior_unclean_exit": true})
                .to_string(),
        )
        .unwrap();
        let counts: BackgroundCounts = Arc::new(|| (3, 2));
        let provider = snapshot_provider_with_background(&root, "install-test", Some(counts));
        let snapshot = provider();
        let metric = |name: &str| {
            snapshot
                .metrics
                .iter()
                .find(|metric| metric.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        assert_eq!(metric("hermes.cron.jobs.enabled").value, 1.0);
        assert_eq!(metric("hermes.cron.jobs.overdue").value, 1.0);
        assert_eq!(metric("hermes.cron.store.writable").value, 1.0);
        assert_eq!(metric("hermes.gateway.background_work").value, 3.0);
        assert_eq!(metric("hermes.gateway.background_delegations").value, 2.0);
        assert_eq!(
            metric("hermes.gateway.previous_exit").attributes["hermes.previous_exit"],
            "unclean"
        );
        assert_eq!(
            metric("hermes.gateway.memory_pressure").attributes["hermes.memory_pressure"],
            "unknown"
        );
    }
}
