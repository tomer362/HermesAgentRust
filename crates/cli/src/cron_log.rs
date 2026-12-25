//! Best-effort structured logging for cron components into `<profile>/logs/agent.log`.
//!
//! Upstream's `cron.scheduler`, `cron.monitor` and `cron.delivery_queue` loggers write through the
//! centralized Hermes logging setup, which appends INFO+ records to `logs/agent.log` with the
//! same timestamp/level/name format and secret redaction as CLI turns (`hermes_logging.py`).
//! The port already has that writer in `logs_cmd::append`; this thin wrapper keeps cron call
//! sites terse and guarantees a logging failure never fails a run.

use std::path::Path;

pub(crate) fn log(root: &Path, level: &str, component: &str, message: &str) {
    let _ = crate::logs_cmd::append(root, level, component, "", message);
}
