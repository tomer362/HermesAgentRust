//! Best-effort structured logging for cron components into `<profile>/logs/agent.log`.
//!
//! Upstream's `cron.scheduler`, `cron.monitor` and `cron.delivery_queue` loggers write through the
//! centralized Hermes logging setup, which appends INFO+ records to `logs/agent.log` with the
//! same timestamp/level/name format and secret redaction as CLI turns (`hermes_logging.py`).
//! The port already has that writer in `logs_cmd::append`; this thin wrapper keeps cron call
//! sites terse and guarantees a logging failure never fails a run.

use std::path::Path;

use chrono::{DateTime, Local, Utc};

pub(crate) fn log(root: &Path, level: &str, component: &str, message: &str) {
    let _ = crate::logs_cmd::append(root, level, component, "", message);
}

/// [`log`] stamped with the scheduler's injected clock (fake `--now` runs stay deterministic in
/// both `agent.log` and the WARNING+ `errors.log` sink).
pub(crate) fn log_at(root: &Path, level: &str, component: &str, message: &str, now: DateTime<Utc>) {
    let _ = crate::logs_cmd::append_at(
        root,
        level,
        component,
        "",
        message,
        now.with_timezone(&Local),
    );
}

/// [`log`] with an RFC 3339 clock string (monitor callers carry `now_iso`); unparseable clocks
/// fall back to wall-clock time so logging never fails a run.
pub(crate) fn log_at_iso(root: &Path, level: &str, component: &str, message: &str, now_iso: &str) {
    match DateTime::parse_from_rfc3339(now_iso) {
        Ok(parsed) => log_at(root, level, component, message, parsed.with_timezone(&Utc)),
        Err(_) => log(root, level, component, message),
    }
}
