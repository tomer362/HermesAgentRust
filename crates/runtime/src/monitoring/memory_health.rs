//! Content-free previous-exit and live memory-pressure health gauges.
//!
//! Bounded port of upstream `gateway/memory_status.py` and
//! `agent/monitoring/memory_health.py`: reads the gateway's own `state/gateway.heartbeat` and
//! `state/gateway.lifecycle.json` files (no IPC, no host probes), classifies MemAvailable/
//! MemTotal pressure with the upstream thresholds and exposes the two monitoring-plane gauges
//! `hermes.gateway.previous_exit` and `hermes.gateway.memory_pressure`. A 1 s sampler memo
//! mirrors `_status_memo` when every gauge callback rebuilds a snapshot; the clock is injectable
//! for deterministic tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{Value, json};

use super::otlp::MetricSignal;

pub const PREVIOUS_EXIT_METRIC: &str = "hermes.gateway.previous_exit";
pub const MEMORY_PRESSURE_METRIC: &str = "hermes.gateway.memory_pressure";
pub const MEMORY_STATUS_TTL_SECONDS: f64 = 1.0;
/// Writer cadence is 30 s; 150 s tolerates a briefly stalled loop without letting a long-dead
/// gateway's last sample pose as current.
pub const HEARTBEAT_FRESH_TTL_SECONDS: f64 = 150.0;

const CRITICAL_AVAILABLE_KIB: i64 = 64 * 1024;
const CRITICAL_AVAILABLE_FRACTION: f64 = 0.05;
const ELEVATED_AVAILABLE_KIB: i64 = 128 * 1024;
const ELEVATED_AVAILABLE_FRACTION: f64 = 0.15;

pub const PRESSURE_CRITICAL: &str = "critical";
/// Every level `classify_pressure` / `collect_memory_status` can return.
pub const PRESSURE_LEVELS: [&str; 4] = ["ok", "elevated", "critical", "unknown"];
const WATCHDOG_EXIT_REASONS: [&str; 2] = ["loop_liveness_watchdog", "shutdown_watchdog"];

/// Coarse memory status; all values are numbers in MB, booleans, enums or opaque ids.
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryHealthStatus {
    pub pressure: String,
    pub gateway_rss_mb: Option<u64>,
    pub system_total_mb: Option<u64>,
    pub system_available_mb: Option<u64>,
    pub swap_used_mb: Option<u64>,
    pub sampled_at: Option<String>,
    pub last_boot_unclean: bool,
    pub last_boot_suspected_oom: bool,
    pub last_boot_watchdog_exit: bool,
    pub last_boot_memory_starved: bool,
    pub last_boot_oom_kill: Option<String>,
    pub boot_id: Option<String>,
}

impl Default for MemoryHealthStatus {
    fn default() -> Self {
        Self {
            pressure: "unknown".to_owned(),
            gateway_rss_mb: None,
            system_total_mb: None,
            system_available_mb: None,
            swap_used_mb: None,
            sampled_at: None,
            last_boot_unclean: false,
            last_boot_suspected_oom: false,
            last_boot_watchdog_exit: false,
            last_boot_memory_starved: false,
            last_boot_oom_kill: None,
            boot_id: None,
        }
    }
}

impl MemoryHealthStatus {
    /// The `/api/status` `memory` block shape (coarse values only).
    pub fn to_json(&self) -> Value {
        json!({
            "pressure": self.pressure,
            "gateway_rss_mb": self.gateway_rss_mb,
            "system_total_mb": self.system_total_mb,
            "system_available_mb": self.system_available_mb,
            "swap_used_mb": self.swap_used_mb,
            "sampled_at": self.sampled_at,
            "last_boot_unclean": self.last_boot_unclean,
            "last_boot_suspected_oom": self.last_boot_suspected_oom,
            "last_boot_watchdog_exit": self.last_boot_watchdog_exit,
            "last_boot_memory_starved": self.last_boot_memory_starved,
            "last_boot_oom_kill": self.last_boot_oom_kill,
            "boot_id": self.boot_id,
        })
    }
}

/// Lifecycle sentinel path (`<home>/state/gateway.lifecycle.json`).
pub fn lifecycle_sentinel_path(home: &Path) -> PathBuf {
    home.join("state").join("gateway.lifecycle.json")
}

/// Loop heartbeat path (`<home>/state/gateway.heartbeat`).
pub fn loop_heartbeat_path(home: &Path) -> PathBuf {
    home.join("state").join("gateway.heartbeat")
}

fn nonneg_int(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    // Bools are a distinct JSON type; floats are rejected because the upstream helper accepts
    // only `int` (not `bool`, not `float`).
    let number = value.as_i64()?;
    (number >= 0).then_some(number)
}

fn megabytes(kib: Option<i64>) -> Option<u64> {
    kib.map(|kib| (kib / 1024) as u64)
}

fn parse_iso(value: &str) -> Option<DateTime<FixedOffset>> {
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed);
    }
    let naive = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    Some(Utc.from_utc_datetime(&naive).fixed_offset())
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// `ok` / `elevated` / `critical` from MemAvailable/MemTotal; `unknown` when the sample is
/// missing/malformed — "could not read it" must never read as "fine".
pub fn classify_pressure(available_kib: Option<i64>, total_kib: Option<i64>) -> &'static str {
    let Some(available) = available_kib.filter(|value| *value >= 0) else {
        return "unknown";
    };
    let fraction = total_kib
        .filter(|total| *total > 0)
        .map(|total| available as f64 / total as f64);
    if available < CRITICAL_AVAILABLE_KIB
        || fraction.is_some_and(|fraction| fraction < CRITICAL_AVAILABLE_FRACTION)
    {
        return PRESSURE_CRITICAL;
    }
    if available < ELEVATED_AVAILABLE_KIB
        || fraction.is_some_and(|fraction| fraction < ELEVATED_AVAILABLE_FRACTION)
    {
        return "elevated";
    }
    "ok"
}

fn is_watchdog_exit_reason(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| WATCHDOG_EXIT_REASONS.contains(&reason))
}

fn prior_watchdog_flags(sentinel: &Value) -> (bool, bool) {
    let watchdog =
        is_watchdog_exit_reason(sentinel.get("prior_exit_reason").and_then(Value::as_str));
    let starved = watchdog
        && sentinel
            .get("prior_host_memory_pressure")
            .and_then(Value::as_str)
            == Some(PRESSURE_CRITICAL);
    (watchdog, starved)
}

/// Collect the memory status from a profile's heartbeat/sentinel files. Never fails: unreadable or
/// corrupt files degrade to `pressure = "unknown"` plus whatever fields could be recovered.
pub fn collect_memory_status(home: Option<&Path>, now: DateTime<Utc>) -> MemoryHealthStatus {
    let mut status = MemoryHealthStatus::default();
    let Some(home) = home else {
        return status;
    };
    let heartbeat = read_json(&loop_heartbeat_path(home));
    let sentinel = read_json(&lifecycle_sentinel_path(home));

    if let Some(heartbeat) = heartbeat {
        let mem = heartbeat.get("mem").and_then(Value::as_object);
        if let Some(mem) = mem {
            status.gateway_rss_mb = megabytes(nonneg_int(mem.get("rss_kib")));
            status.system_total_mb = megabytes(nonneg_int(mem.get("mem_total_kib")));
            status.system_available_mb = megabytes(nonneg_int(mem.get("mem_available_kib")));
            status.swap_used_mb = megabytes(nonneg_int(mem.get("swap_used_kib")));
        }
        if let Some(sampled_at) = heartbeat
            .get("updated_at")
            .and_then(Value::as_str)
            .and_then(parse_iso)
        {
            status.sampled_at = Some(sampled_at.to_rfc3339());
            let age_ms = now
                .signed_duration_since(sampled_at.with_timezone(&Utc))
                .num_milliseconds();
            // Stale sample: numbers still reported (sampled_at says when) but pressure stays
            // "unknown" so a dead gateway's final gasp cannot render a live "critical" banner.
            if (0..=(HEARTBEAT_FRESH_TTL_SECONDS * 1000.0) as i64).contains(&age_ms)
                && let Some(mem) = mem
            {
                let available = nonneg_int(mem.get("mem_available_kib"));
                let total = nonneg_int(mem.get("mem_total_kib"));
                status.pressure = classify_pressure(available, total).to_owned();
            }
        }
    }

    if let Some(sentinel) = sentinel {
        status.last_boot_unclean = sentinel
            .get("prior_unclean_exit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        status.last_boot_suspected_oom = sentinel
            .get("prior_suspected_oom")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let scope = sentinel.get("prior_oom_kill_scope").and_then(Value::as_str);
        if sentinel.get("prior_oom_kill_seen").and_then(Value::as_bool) == Some(true)
            && matches!(scope, Some("cgroup" | "host"))
        {
            status.last_boot_oom_kill = scope.map(str::to_owned);
        }
        let (watchdog, starved) = prior_watchdog_flags(&sentinel);
        status.last_boot_watchdog_exit = watchdog;
        status.last_boot_memory_starved = starved;
        status.boot_id = sentinel
            .get("started_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
    }

    status
}

/// Closed-set label for the previous gateway life, worst-first (upstream
/// `_PREVIOUS_EXIT_PRECEDENCE`): host-scope OOM-kill activity is weaker evidence than the
/// gateway's own watchdog verdict.
pub fn previous_exit_class(status: &MemoryHealthStatus) -> &'static str {
    if status.last_boot_oom_kill.as_deref() == Some("cgroup") {
        return "oom_kill_cgroup";
    }
    if status.last_boot_memory_starved {
        return "watchdog_memory_starved";
    }
    if status.last_boot_watchdog_exit {
        return "watchdog";
    }
    if status.last_boot_oom_kill.as_deref() == Some("host") {
        return "oom_kill_host";
    }
    if status.last_boot_suspected_oom {
        return "suspected_oom";
    }
    if status.last_boot_unclean {
        return "unclean";
    }
    if status.boot_id.is_some() {
        "none"
    } else {
        "unknown"
    }
}

/// Build the two gauges with value 1 and the bounded label attribute carrying the base
/// attributes (service.instance.id etc.) of the gateway snapshot.
pub fn build_memory_health_metrics(
    base: &BTreeMap<String, String>,
    status: &MemoryHealthStatus,
) -> Vec<MetricSignal> {
    let with_label = |key: &str, value: &str| {
        let mut attributes = base.clone();
        attributes.insert(key.to_owned(), value.to_owned());
        attributes
    };
    vec![
        MetricSignal {
            name: PREVIOUS_EXIT_METRIC.to_owned(),
            value: 1.0,
            attributes: with_label("hermes.previous_exit", previous_exit_class(status)),
        },
        MetricSignal {
            name: MEMORY_PRESSURE_METRIC.to_owned(),
            value: 1.0,
            attributes: with_label("hermes.memory_pressure", &status.pressure),
        },
    ]
}

/// `collect_memory_status()` for one home, reused for 1 s of monotonic time so every gauge
/// callback in one collection normally shares the read (two cold callbacks may both read).
#[derive(Default)]
pub struct MemoryHealthSampler {
    memo: Mutex<Option<Memo>>,
}

struct Memo {
    key: PathBuf,
    at: f64,
    status: MemoryHealthStatus,
}

impl MemoryHealthSampler {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Memo>> {
        self.memo.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn collect(
        &self,
        home: &Path,
        now_utc: DateTime<Utc>,
        monotonic_now: f64,
    ) -> MemoryHealthStatus {
        let key = lifecycle_sentinel_path(home);
        {
            let memo = self.lock();
            if let Some(entry) = memo.as_ref() {
                let age = monotonic_now - entry.at;
                if entry.key == key && (0.0..MEMORY_STATUS_TTL_SECONDS).contains(&age) {
                    return entry.status.clone();
                }
            }
        }
        let status = collect_memory_status(Some(home), now_utc);
        *self.lock() = Some(Memo {
            key,
            at: monotonic_now,
            status: status.clone(),
        });
        status
    }

    /// Production helper using the real clock and a module-local monotonic base.
    pub fn collect_now(&self, home: &Path) -> MemoryHealthStatus {
        self.collect(home, Utc::now(), process_monotonic_now())
    }

    pub fn clear(&self) {
        *self.lock() = None;
    }
}

fn process_monotonic_now() -> f64 {
    static START: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    START.elapsed().as_secs_f64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    const BASE: [(&str, &str); 3] = [
        ("service.instance.id", "sha256:abc"),
        ("service.version", "1.0"),
        ("hermes.supervision_mode", "systemd"),
    ];

    fn base() -> BTreeMap<String, String> {
        BASE.into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    fn claim(home: &Path, prior: Value) {
        let path = lifecycle_sentinel_path(home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut payload = json!({
            "phase": "running",
            "pid": 1,
            "started_at": "2026-11-05T01:00:00+00:00",
        });
        if let (Some(dst), Some(src)) = (payload.as_object_mut(), prior.as_object()) {
            for (key, value) in src {
                dst.insert(key.clone(), value.clone());
            }
        }
        fs::write(path, payload.to_string()).unwrap();
    }

    fn claim_without_boot_id(home: &Path, prior: Value) {
        let path = lifecycle_sentinel_path(home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, prior.to_string()).unwrap();
    }

    fn heartbeat(home: &Path, available_kib: i64, age_s: f64) {
        let path = loop_heartbeat_path(home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let at = Utc::now() - chrono::Duration::seconds(age_s as i64);
        fs::write(
            path,
            json!({
                "pid": 1,
                "updated_at": at.to_rfc3339(),
                "monotonic": 1.0,
                "mem": {
                    "rss_kib": 100_000,
                    "mem_total_kib": 8_000_000,
                    "mem_available_kib": available_kib,
                },
            })
            .to_string(),
        )
        .unwrap();
    }

    fn status_at(home: &Path, now: DateTime<Utc>) -> MemoryHealthStatus {
        collect_memory_status(Some(home), now)
    }

    #[test]
    fn previous_exit_gauge_names_the_most_specific_verdict() {
        let starved = json!({"prior_exit_reason": "loop_liveness_watchdog", "prior_host_memory_pressure": "critical"});
        let suspected = json!({"prior_unclean_exit": true, "prior_suspected_oom": true});
        let cases: Vec<(&str, Value)> = vec![
            (
                "oom_kill_cgroup",
                json!({"prior_unclean_exit": true, "prior_suspected_oom": true, "prior_exit_reason": "loop_liveness_watchdog", "prior_host_memory_pressure": "critical", "prior_oom_kill_seen": true, "prior_oom_kill_scope": "cgroup"}),
            ),
            ("watchdog_memory_starved", starved),
            (
                "watchdog",
                json!({"prior_exit_reason": "shutdown_watchdog", "prior_oom_kill_seen": true, "prior_oom_kill_scope": "host"}),
            ),
            (
                "oom_kill_host",
                json!({"prior_unclean_exit": true, "prior_suspected_oom": true, "prior_oom_kill_seen": true, "prior_oom_kill_scope": "host"}),
            ),
            ("suspected_oom", suspected),
            ("unclean", json!({"prior_unclean_exit": true})),
            ("none", json!({})),
        ];
        for (expected, prior) in cases {
            let dir = tempfile::tempdir().unwrap();
            claim(dir.path(), prior);
            let status = status_at(dir.path(), Utc::now());
            let metrics = build_memory_health_metrics(&base(), &status);
            let metric = metrics
                .iter()
                .find(|metric| metric.name == PREVIOUS_EXIT_METRIC)
                .unwrap();
            assert_eq!(metric.value, 1.0);
            assert_eq!(metric.attributes["hermes.previous_exit"], expected);
            assert_eq!(metric.attributes["service.instance.id"], "sha256:abc");
        }
    }

    #[test]
    fn previous_exit_is_unknown_without_a_ledger_claim() {
        let dir = tempfile::tempdir().unwrap();
        let status = status_at(dir.path(), Utc::now());
        assert_eq!(previous_exit_class(&status), "unknown");
        let metrics = build_memory_health_metrics(&base(), &status);
        assert_eq!(metrics[0].attributes["hermes.previous_exit"], "unknown");
    }

    #[test]
    fn memory_pressure_gauge_matches_fresh_heartbeat_and_stale_is_unknown() {
        let now = Utc::now();
        let cases = [
            (4_000_000, 5.0, "ok"),
            (1_000_000, 5.0, "elevated"),
            (32_000, 5.0, "critical"),
            (32_000, 600.0, "unknown"),
        ];
        for (available, age_s, expected) in cases {
            let dir = tempfile::tempdir().unwrap();
            claim(dir.path(), json!({}));
            heartbeat(dir.path(), available, age_s);
            let status = status_at(dir.path(), now);
            assert_eq!(status.pressure, expected, "{available} {age_s}");
            let metrics = build_memory_health_metrics(&base(), &status);
            let metric = metrics
                .iter()
                .find(|metric| metric.name == MEMORY_PRESSURE_METRIC)
                .unwrap();
            assert_eq!(metric.value, 1.0);
            assert_eq!(metric.attributes["hermes.memory_pressure"], expected);
            assert_eq!(metric.attributes["service.version"], "1.0");
        }
    }

    #[test]
    fn memory_pressure_is_unknown_without_a_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let status = status_at(dir.path(), Utc::now());
        assert_eq!(status.pressure, "unknown");
        assert_eq!(status.gateway_rss_mb, None);
        assert_eq!(status.last_boot_oom_kill, None);
        let json = status.to_json();
        assert_eq!(json["pressure"], "unknown");
        assert_eq!(json["last_boot_unclean"], false);
    }

    #[test]
    fn classify_pressure_uses_absolute_and_fractional_floors() {
        assert_eq!(classify_pressure(None, Some(1000)), "unknown");
        // Total 0 disables the fraction check, but the absolute floor still applies.
        assert_eq!(classify_pressure(Some(10), Some(0)), "critical");
        assert_eq!(classify_pressure(Some(4_000_000), Some(0)), "ok");
        assert_eq!(
            classify_pressure(Some(63 * 1024), Some(8_000_000)),
            "critical"
        );
        // 4% of total triggers critical even above the absolute floor.
        assert_eq!(
            classify_pressure(Some(400_000), Some(10_000_000)),
            "critical"
        );
        assert_eq!(
            classify_pressure(Some(127 * 1024), Some(2_000_000)),
            "elevated"
        );
        assert_eq!(
            classify_pressure(Some(1_400_000), Some(10_000_000)),
            "elevated"
        );
        assert_eq!(classify_pressure(Some(1_500_000), Some(10_000_000)), "ok");
        assert_eq!(classify_pressure(Some(4_000_000), Some(8_000_000)), "ok");
    }

    #[test]
    fn sentinel_oom_scope_requires_seen_true_and_known_scope() {
        let dir = tempfile::tempdir().unwrap();
        claim_without_boot_id(
            dir.path(),
            json!({"prior_oom_kill_seen": true, "prior_oom_kill_scope": "weird"}),
        );
        let status = status_at(dir.path(), Utc::now());
        assert_eq!(status.last_boot_oom_kill, None);
        assert_eq!(previous_exit_class(&status), "unknown");

        claim_without_boot_id(
            dir.path(),
            json!({"prior_oom_kill_seen": true, "prior_oom_kill_scope": "cgroup"}),
        );
        let status = status_at(dir.path(), Utc::now());
        assert_eq!(status.last_boot_oom_kill.as_deref(), Some("cgroup"));
        assert_eq!(previous_exit_class(&status), "oom_kill_cgroup");
    }

    #[test]
    fn sampler_memoizes_reads_for_one_second_of_monotonic_time() {
        let dir = tempfile::tempdir().unwrap();
        claim(dir.path(), json!({}));
        let sampler = Arc::new(MemoryHealthSampler::new());
        let now = Utc::now();
        let first = sampler.collect(dir.path(), now, 1000.0);
        assert_eq!(previous_exit_class(&first), "none");
        claim(dir.path(), json!({"prior_unclean_exit": true}));
        // Within 1 s the previous status is reused.
        let cached = sampler.collect(dir.path(), now, 1000.5);
        assert_eq!(previous_exit_class(&cached), "none");
        // Past 1 s the file is re-read.
        let refreshed = sampler.collect(dir.path(), now, 1001.0);
        assert_eq!(previous_exit_class(&refreshed), "unclean");
        sampler.clear();
    }
}
