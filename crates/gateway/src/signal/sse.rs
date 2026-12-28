//! Signal daemon SSE listener helpers, modelled on upstream
//! `plugins/platforms/signal/adapter.py` (`_sse_listener`, `_handle_sse_line`, `_health_monitor`).
//!
//! The decoder keeps a UTF-8 line buffer across HTTP chunks and classifies keepalive comments
//! (`:` lines), `data:` payloads and other SSE fields. The health state machine is pure and takes
//! caller-supplied monotonic milliseconds so tests can use a fake clock.

pub const SSE_RETRY_DELAY_INITIAL_MS: u64 = 2_000;
pub const SSE_RETRY_DELAY_MAX_MS: u64 = 60_000;
pub const HEALTH_CHECK_INTERVAL_MS: u64 = 30_000;
pub const HEALTH_CHECK_STALE_THRESHOLD_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseLine {
    /// A `:` comment line (keepalive); counts as activity.
    Comment,
    /// A `data:` payload with the field value trimmed.
    Data(String),
    /// Any other non-empty SSE field/line.
    Other,
}

/// Incremental SSE line decoder preserving partial lines across chunks.
#[derive(Debug, Default)]
pub struct SseBuffer {
    buffer: String,
}

impl SseBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one decoded chunk and return all complete lines in order. Invalid UTF-8 is replaced
    /// lossily; blank lines are skipped.
    pub fn push(&mut self, chunk: &str) -> Vec<SseLine> {
        self.buffer.push_str(chunk);
        let mut lines = Vec::new();
        while let Some(index) = self.buffer.find('\n') {
            let raw: String = self.buffer.drain(..=index).collect();
            let line = raw.trim_end_matches(['\r', '\n']).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with(':') {
                lines.push(SseLine::Comment);
            } else if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if !data.is_empty() {
                    lines.push(SseLine::Data(data.to_owned()));
                }
            } else {
                lines.push(SseLine::Other);
            }
        }
        lines
    }

    /// Remaining partial line (for diagnostics/tests).
    pub fn pending(&self) -> &str {
        &self.buffer
    }
}

/// Pure SSE activity/health monitor state.
#[derive(Debug, Clone)]
pub struct SseHealth {
    last_activity_ms: u64,
    stale_threshold_ms: u64,
}

impl SseHealth {
    pub fn new(now_ms: u64, stale_threshold_ms: u64) -> Self {
        Self {
            last_activity_ms: now_ms,
            stale_threshold_ms,
        }
    }

    pub fn record_activity(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
    }

    pub fn last_activity_ms(&self) -> u64 {
        self.last_activity_ms
    }

    /// True when the stream produced no activity (data or keepalive comment) for longer than the
    /// stale threshold and the daemon health check should run.
    pub fn is_stale(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_activity_ms) > self.stale_threshold_ms
    }

    /// A healthy daemon with a quiet stream resets the activity stamp so repeated warnings/checks
    /// do not pile up.
    pub fn mark_daemon_healthy(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_buffers_partial_lines_and_classifies_fields() {
        let mut decoder = SseBuffer::new();
        assert_eq!(
            decoder.push(": keepalive\n\ndata: {\"a\":"),
            vec![SseLine::Comment]
        );
        assert_eq!(decoder.pending(), "data: {\"a\":");
        let lines = decoder.push("1}\nretry: 1000\n");
        assert_eq!(
            lines,
            vec![SseLine::Data("{\"a\":1}".to_owned()), SseLine::Other,]
        );
        assert!(decoder.pending().is_empty());
        // CRLF and blank-only comments.
        assert_eq!(
            decoder.push(": ping\r\ndata:  trimmed  \r\n"),
            vec![SseLine::Comment, SseLine::Data("trimmed".to_owned()),]
        );
    }

    #[test]
    fn health_tracks_activity_and_staleness_with_fake_clock() {
        let mut health = SseHealth::new(1_000, 120_000);
        assert!(!health.is_stale(121_000));
        assert!(health.is_stale(121_001));
        health.record_activity(130_000);
        assert_eq!(health.last_activity_ms(), 130_000);
        assert!(!health.is_stale(250_000));
        assert!(health.is_stale(250_001));
        // A healthy daemon with a quiet stream refreshes the activity stamp.
        health.mark_daemon_healthy(300_000);
        assert!(!health.is_stale(420_000));
    }
}
