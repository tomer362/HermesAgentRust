//! Content-free cron service-health metrics and execution telemetry projection.
//!
//! Bounded port of upstream `agent/monitoring/cron_health.py`: reads injected service probes
//! (`CronHealthReader`) so hosts/tests can supply cron jobs, ticker freshness markers, running
//! executions and degraded-store records deterministically. Each metric group is individually
//! fail-open: one failing probe skips only that group's gauges.
//!
//! ```text
//! hermes.cron.scheduler.heartbeat_age_seconds   (only when a marker exists)
//! hermes.cron.scheduler.last_success_age_seconds (only when a marker exists)
//! hermes.cron.scheduler.catch_up_occurrences
//! hermes.cron.jobs.enabled
//! hermes.cron.jobs.overdue
//! hermes.cron.jobs.running
//! hermes.cron.store.writable
//! hermes.cron.store.skipped_runs
//! ```

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::Value;

use super::emitter::{MonitoringEmitter, get_emitter};
use super::otlp::MetricSignal;
use crate::cron_expression::CronExpression;
use crate::cron_store_health::StoreDegraded;

pub const HEARTBEAT_AGE_METRIC: &str = "hermes.cron.scheduler.heartbeat_age_seconds";
pub const LAST_SUCCESS_AGE_METRIC: &str = "hermes.cron.scheduler.last_success_age_seconds";
pub const CATCH_UP_OCCURRENCES_METRIC: &str = "hermes.cron.scheduler.catch_up_occurrences";
pub const JOBS_ENABLED_METRIC: &str = "hermes.cron.jobs.enabled";
pub const JOBS_OVERDUE_METRIC: &str = "hermes.cron.jobs.overdue";
pub const JOBS_RUNNING_METRIC: &str = "hermes.cron.jobs.running";
pub const STORE_WRITABLE_METRIC: &str = "hermes.cron.store.writable";
pub const STORE_SKIPPED_RUNS_METRIC: &str = "hermes.cron.store.skipped_runs";

const TERMINAL_STATUSES: [&str; 5] = ["completed", "failed", "unknown", "cancelled", "missed"];
const MIN_GRACE_SECONDS: i64 = 120;
const MAX_GRACE_SECONDS: i64 = 7200;
const MAX_GRACE_MINUTES: i64 = 24 * 60;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CronHealthSnapshot {
    pub metrics: Vec<MetricSignal>,
    pub events: Vec<Value>,
}

/// Injectable cron health probes. Every method has a safe default so tests and hosts can
/// override only the signals they own; any method may return `Err`/panic and only its metric
/// group is skipped.
pub trait CronHealthReader: Send + Sync {
    /// Wall clock used to judge `hermes.cron.jobs.overdue`.
    fn now(&self) -> DateTime<FixedOffset> {
        chrono::Local::now().fixed_offset()
    }

    /// Seconds since the ticker loop last iterated (`None` when no marker exists).
    fn ticker_heartbeat_age(&self) -> Result<Option<f64>, String> {
        Ok(None)
    }

    /// Seconds since the ticker last completed a pass without raising.
    fn ticker_success_age(&self) -> Result<Option<f64>, String> {
        Ok(None)
    }

    /// Profile-local stale-schedule catch-up counter (`cron/catch_up_occurrences`).
    fn catch_up_occurrences(&self) -> Result<u64, String> {
        Ok(0)
    }

    /// Jobs loaded from the cron store; only `enabled`/`next_run_at`/`schedule`/`grace_minutes`/
    /// `timezone` are inspected.
    fn jobs(&self) -> Result<Vec<Value>, String> {
        Ok(Vec::new())
    }

    /// Number of executions currently claimed/running.
    fn running_jobs(&self) -> Result<u64, String> {
        Ok(0)
    }

    /// Degraded-store records (host-wide: every profile ticked by this process).
    fn degraded_stores(&self) -> Result<Vec<StoreDegraded>, String> {
        Ok(Vec::new())
    }
}

/// Reader with no sources: emits zero jobs/store counts and omits freshness gauges.
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyCronHealthReader;

impl CronHealthReader for EmptyCronHealthReader {}

fn metric(name: &str, value: f64) -> MetricSignal {
    MetricSignal {
        name: name.to_owned(),
        value,
        attributes: BTreeMap::new(),
    }
}

/// Build the cron service-health snapshot. Groups are independently fail-open, matching
/// upstream `_METRIC_GROUPS`.
pub fn build_cron_health_snapshot(reader: &dyn CronHealthReader) -> CronHealthSnapshot {
    let mut metrics = Vec::new();

    if let Ok(Ok(Some(age))) =
        std::panic::catch_unwind(AssertUnwindSafe(|| reader.ticker_heartbeat_age()))
    {
        metrics.push(metric(HEARTBEAT_AGE_METRIC, age.max(0.0)));
    }
    if let Ok(Ok(Some(age))) =
        std::panic::catch_unwind(AssertUnwindSafe(|| reader.ticker_success_age()))
    {
        metrics.push(metric(LAST_SUCCESS_AGE_METRIC, age.max(0.0)));
    }
    if let Ok(Ok(count)) =
        std::panic::catch_unwind(AssertUnwindSafe(|| reader.catch_up_occurrences()))
    {
        metrics.push(metric(CATCH_UP_OCCURRENCES_METRIC, count as f64));
    }
    if let Ok(Ok(jobs)) = std::panic::catch_unwind(AssertUnwindSafe(|| reader.jobs())) {
        let now = std::panic::catch_unwind(AssertUnwindSafe(|| reader.now()))
            .unwrap_or_else(|_| Utc::now().fixed_offset());
        let enabled: Vec<&Value> = jobs
            .iter()
            .filter(|job| job.get("enabled").and_then(Value::as_bool).unwrap_or(true))
            .collect();
        metrics.push(metric(JOBS_ENABLED_METRIC, enabled.len() as f64));
        let overdue = enabled
            .iter()
            .filter(|job| job_is_overdue(job, now))
            .count();
        metrics.push(metric(JOBS_OVERDUE_METRIC, overdue as f64));
    }
    if let Ok(Ok(count)) = std::panic::catch_unwind(AssertUnwindSafe(|| reader.running_jobs())) {
        metrics.push(metric(JOBS_RUNNING_METRIC, count as f64));
    }
    if let Ok(Ok(records)) = std::panic::catch_unwind(AssertUnwindSafe(|| reader.degraded_stores()))
    {
        let writable = if records.is_empty() { 1.0 } else { 0.0 };
        let skipped: usize = records.iter().map(StoreDegraded::skipped_runs).sum();
        metrics.push(metric(STORE_WRITABLE_METRIC, writable));
        metrics.push(metric(STORE_SKIPPED_RUNS_METRIC, skipped as f64));
    }

    CronHealthSnapshot {
        metrics,
        events: Vec::new(),
    }
}

/// Tolerant `grace_minutes` normalization matching upstream `normalize_grace_minutes`: `None`
/// for absent/invalid/bool/out-of-range, `Some(minutes)` for 0..=1440 (whole floats accepted).
pub fn normalize_grace_minutes(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    let minutes = match value {
        Value::Null | Value::Bool(_) => return None,
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer
            } else {
                let float = number.as_f64()?;
                if !float.is_finite() || float.fract() != 0.0 {
                    return None;
                }
                float as i64
            }
        }
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            text.parse::<i64>().ok()?
        }
        _ => return None,
    };
    (0..=MAX_GRACE_MINUTES)
        .contains(&minutes)
        .then_some(minutes)
}

fn parse_job_time(value: &str, now: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed);
    }
    let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    now.offset().from_local_datetime(&naive).single()
}

fn job_zone(job: &Value) -> Tz {
    job.get("timezone")
        .and_then(Value::as_str)
        .and_then(|zone| zone.trim().parse::<Tz>().ok())
        .unwrap_or(Tz::UTC)
}

fn cadence_seconds(
    job: &Value,
    schedule: &serde_json::Map<String, Value>,
    now: DateTime<FixedOffset>,
) -> Option<f64> {
    let kind = schedule.get("kind").and_then(Value::as_str)?;
    match kind {
        "interval" => {
            let minutes = match schedule.get("minutes")? {
                Value::Number(number) => number.as_f64()?,
                Value::String(text) => text.trim().parse::<f64>().ok()?,
                _ => return None,
            };
            (minutes > 0.0 && minutes.is_finite()).then_some(minutes * 60.0)
        }
        "cron" => {
            let expr = schedule.get("expr").and_then(Value::as_str)?.trim();
            if expr.is_empty() {
                return None;
            }
            let expression = CronExpression::parse(expr).ok()?;
            let zone = job_zone(job);
            let anchor = now.with_timezone(&zone).fixed_offset();
            let period = expression.cadence_seconds(anchor, zone).ok()??;
            (period > 0).then_some(period as f64)
        }
        _ => None,
    }
}

/// Upstream `_compute_grace_seconds`: explicit `grace_minutes` (floored at 120 s), else half the
/// schedule cadence clamped to `[120 s, 2 h]`, else the 120 s fallback.
pub fn schedule_grace_seconds(
    job: &Value,
    schedule: &serde_json::Map<String, Value>,
    now: DateTime<FixedOffset>,
) -> i64 {
    if let Some(minutes) = normalize_grace_minutes(job.get("grace_minutes")) {
        return (minutes * 60).max(MIN_GRACE_SECONDS);
    }
    let Some(period) = cadence_seconds(job, schedule, now) else {
        return MIN_GRACE_SECONDS;
    };
    let half = (period.floor() as i64) / 2;
    half.clamp(MIN_GRACE_SECONDS, MAX_GRACE_SECONDS)
}

/// Upstream `cron_health._is_overdue`: enabled jobs with a valid `next_run_at` and a schedule
/// object are overdue once `now - next_run_at` exceeds the job's grace window. A per-job grace
/// override moves the same overdue line the scheduler uses.
pub fn job_is_overdue(job: &Value, now: DateTime<FixedOffset>) -> bool {
    if !job.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
        return false;
    }
    let Some(next_run) = job
        .get("next_run_at")
        .and_then(Value::as_str)
        .and_then(|raw| parse_job_time(raw, now))
    else {
        return false;
    };
    let Some(schedule) = job.get("schedule").and_then(Value::as_object) else {
        return false;
    };
    let grace = schedule_grace_seconds(job, schedule, now);
    let lateness_ms = now.signed_duration_since(next_run).num_milliseconds();
    lateness_ms as f64 / 1000.0 > grace as f64
}

/// Project one execution record and emit it on the injected emitter. Terminal statuses flush
/// synchronously (bounded 1 s) so a collector sees the final state before a worker exits,
/// mirroring upstream `emit_execution_state`. Fully fail-open; returns the projected event.
pub fn emit_execution_state_with(
    record: Option<&Value>,
    delivery_outcome: Option<&str>,
    emitter: &Arc<MonitoringEmitter>,
) -> Option<Value> {
    let record = record?;
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        let event = super::health::project_execution_event(record, delivery_outcome);
        let status = event
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let _ = emitter.emit(event.clone());
        if TERMINAL_STATUSES.contains(&status.as_str()) {
            let _ = emitter.flush(Duration::from_secs(1));
        }
        event
    }))
    .ok()
}

/// Process-wide emitter convenience matching upstream `cron_health.emit_execution_state`.
pub fn emit_execution_state(
    record: Option<&Value>,
    delivery_outcome: Option<&str>,
) -> Option<Value> {
    emit_execution_state_with(record, delivery_outcome, &get_emitter())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    struct FakeReader {
        heartbeat: Result<Option<f64>, String>,
        success: Result<Option<f64>, String>,
        catch_up: Result<u64, String>,
        jobs: Result<Vec<Value>, String>,
        running: Result<u64, String>,
        stores: Result<Vec<StoreDegraded>, String>,
        now: DateTime<FixedOffset>,
    }

    impl Default for FakeReader {
        fn default() -> Self {
            Self {
                heartbeat: Ok(Some(12.0)),
                success: Ok(Some(34.0)),
                catch_up: Ok(2),
                jobs: Ok(vec![
                    json!({"id": "a", "enabled": true, "schedule": {"kind": "interval", "minutes": 30}, "next_run_at": "2030-01-01T10:00:00Z"}),
                    json!({"id": "b", "enabled": true, "schedule": {"kind": "interval", "minutes": 30}, "next_run_at": "2030-01-01T09:00:00Z"}),
                    json!({"id": "c", "enabled": false, "schedule": {"kind": "interval", "minutes": 30}, "next_run_at": "2030-01-01T09:00:00Z"}),
                ]),
                running: Ok(1),
                stores: Ok(Vec::new()),
                now: DateTime::parse_from_rfc3339("2030-01-01T10:10:00Z").unwrap(),
            }
        }
    }

    impl CronHealthReader for FakeReader {
        fn now(&self) -> DateTime<FixedOffset> {
            self.now
        }
        fn ticker_heartbeat_age(&self) -> Result<Option<f64>, String> {
            self.heartbeat.clone()
        }
        fn ticker_success_age(&self) -> Result<Option<f64>, String> {
            self.success.clone()
        }
        fn catch_up_occurrences(&self) -> Result<u64, String> {
            self.catch_up.clone()
        }
        fn jobs(&self) -> Result<Vec<Value>, String> {
            self.jobs.clone()
        }
        fn running_jobs(&self) -> Result<u64, String> {
            self.running.clone()
        }
        fn degraded_stores(&self) -> Result<Vec<StoreDegraded>, String> {
            self.stores.clone()
        }
    }

    fn value(snapshot: &CronHealthSnapshot, name: &str) -> f64 {
        snapshot
            .metrics
            .iter()
            .find(|metric| metric.name == name)
            .unwrap()
            .value
    }

    #[test]
    fn snapshot_emits_upstream_metric_vocabulary_and_values() {
        let snapshot = build_cron_health_snapshot(&FakeReader::default());
        assert_eq!(value(&snapshot, HEARTBEAT_AGE_METRIC), 12.0);
        assert_eq!(value(&snapshot, LAST_SUCCESS_AGE_METRIC), 34.0);
        assert_eq!(value(&snapshot, CATCH_UP_OCCURRENCES_METRIC), 2.0);
        assert_eq!(value(&snapshot, JOBS_ENABLED_METRIC), 2.0);
        // Job b is 70 minutes late beyond the 15-minute half-period grace; a is on time.
        assert_eq!(value(&snapshot, JOBS_OVERDUE_METRIC), 1.0);
        assert_eq!(value(&snapshot, JOBS_RUNNING_METRIC), 1.0);
        assert_eq!(value(&snapshot, STORE_WRITABLE_METRIC), 1.0);
        assert_eq!(value(&snapshot, STORE_SKIPPED_RUNS_METRIC), 0.0);
        let names: Vec<&str> = snapshot
            .metrics
            .iter()
            .map(|metric| metric.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                HEARTBEAT_AGE_METRIC,
                LAST_SUCCESS_AGE_METRIC,
                CATCH_UP_OCCURRENCES_METRIC,
                JOBS_ENABLED_METRIC,
                JOBS_OVERDUE_METRIC,
                JOBS_RUNNING_METRIC,
                STORE_WRITABLE_METRIC,
                STORE_SKIPPED_RUNS_METRIC,
            ]
        );
    }

    #[test]
    fn missing_freshness_markers_skip_only_their_gauges_and_degraded_store_exports_counts() {
        let reader = FakeReader {
            heartbeat: Ok(None),
            success: Ok(None),
            stores: Ok(vec![StoreDegraded {
                store: "/tmp/cron".into(),
                since: 1.0,
                error: "OS error 28".into(),
                recovered_at: None,
                sites: Default::default(),
                skipped: [("j".to_owned(), "t".to_owned())].into_iter().collect(),
                last_probe: None,
            }]),
            ..FakeReader::default()
        };
        let snapshot = build_cron_health_snapshot(&reader);
        assert!(
            !snapshot
                .metrics
                .iter()
                .any(|metric| metric.name == HEARTBEAT_AGE_METRIC)
        );
        assert!(
            !snapshot
                .metrics
                .iter()
                .any(|metric| metric.name == LAST_SUCCESS_AGE_METRIC)
        );
        assert_eq!(value(&snapshot, STORE_WRITABLE_METRIC), 0.0);
        assert_eq!(value(&snapshot, STORE_SKIPPED_RUNS_METRIC), 1.0);
    }

    #[test]
    fn failing_or_panicking_group_is_fail_open_while_other_groups_still_export() {
        struct PanicReader;
        impl CronHealthReader for PanicReader {
            fn ticker_heartbeat_age(&self) -> Result<Option<f64>, String> {
                panic!("probe exploded");
            }
            fn ticker_success_age(&self) -> Result<Option<f64>, String> {
                Err("unavailable".into())
            }
            fn catch_up_occurrences(&self) -> Result<u64, String> {
                Ok(3)
            }
            fn jobs(&self) -> Result<Vec<Value>, String> {
                Err("store unreadable".into())
            }
            fn running_jobs(&self) -> Result<u64, String> {
                Ok(2)
            }
            fn degraded_stores(&self) -> Result<Vec<StoreDegraded>, String> {
                Err("registry poisoned".into())
            }
        }
        let snapshot = build_cron_health_snapshot(&PanicReader);
        assert_eq!(snapshot.metrics.len(), 2);
        assert_eq!(value(&snapshot, CATCH_UP_OCCURRENCES_METRIC), 3.0);
        assert_eq!(value(&snapshot, JOBS_RUNNING_METRIC), 2.0);
    }

    #[test]
    fn overdue_grace_respects_interval_cron_and_override_edges() {
        let now = DateTime::parse_from_rfc3339("2030-01-01T10:00:00Z").unwrap();
        let overdue = |job: Value| job_is_overdue(&job, now);
        // 30m interval -> grace 900s. Exactly at grace is not overdue; one second past is.
        assert!(!overdue(json!({
            "schedule": {"kind": "interval", "minutes": 30},
            "next_run_at": "2030-01-01T09:45:00Z",
        })));
        assert!(overdue(json!({
            "schedule": {"kind": "interval", "minutes": 30},
            "next_run_at": "2030-01-01T09:44:59Z",
        })));
        // Hourly cron -> grace 1800s.
        assert!(!overdue(json!({
            "schedule": {"kind": "cron", "expr": "0 * * * *"},
            "next_run_at": "2030-01-01T09:30:00Z",
        })));
        assert!(overdue(json!({
            "schedule": {"kind": "cron", "expr": "0 * * * *"},
            "next_run_at": "2030-01-01T09:29:59Z",
        })));
        // Explicit 0 floors at 120s; explicit 60m extends to 3600s.
        assert!(overdue(json!({
            "schedule": {"kind": "interval", "minutes": 30},
            "grace_minutes": 0,
            "next_run_at": "2030-01-01T09:57:59Z",
        })));
        assert!(!overdue(json!({
            "schedule": {"kind": "interval", "minutes": 30},
            "grace_minutes": 60,
            "next_run_at": "2030-01-01T09:00:01Z",
        })));
        // Disabled, malformed/naive-free missing timestamps, and missing schedule are not overdue.
        assert!(!overdue(json!({
            "enabled": false,
            "schedule": {"kind": "interval", "minutes": 1},
            "next_run_at": "2020-01-01T00:00:00Z",
        })));
        assert!(!overdue(
            json!({"schedule": {"kind": "interval", "minutes": 1}})
        ));
        assert!(!overdue(json!({"next_run_at": "2020-01-01T00:00:00Z"})));
        // A naive timestamp inherits the supplied now offset.
        assert!(overdue(json!({
            "schedule": {"kind": "interval", "minutes": 1},
            "next_run_at": "2030-01-01T09:00:00",
        })));
    }

    #[test]
    fn terminal_execution_event_is_emitted_and_flushed_synchronously() {
        let emitter = Arc::new(MonitoringEmitter::new(true));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let subscriber: super::super::emitter::Subscriber = Arc::new(move |batch| {
            seen_clone.lock().unwrap().extend(batch.iter().cloned());
        });
        emitter.subscribe(subscriber);
        let event = emit_execution_state_with(
            Some(&json!({
                "job_id": "private-job",
                "source": "builtin",
                "status": "completed",
                "claimed_at": "2026-07-24T12:00:00Z",
                "finished_at": "2026-07-24T12:00:01.500Z",
            })),
            Some("delivered"),
            &emitter,
        )
        .unwrap();
        assert_eq!(event["status"], "completed");
        assert_eq!(event["delivery_outcome"], "delivered");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["event"], "cron_execution");
        assert!(seen[0]["job_key"].as_str().unwrap().starts_with("sha256:"));
        assert!(!seen[0].to_string().contains("private-job"));
        emitter.close();
        // `None` record never emits.
        assert!(emit_execution_state_with(None, None, &emitter).is_none());
    }
}
