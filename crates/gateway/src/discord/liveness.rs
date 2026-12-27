//! Discord Gateway WebSocket liveness probe.
//!
//! Ports the health evaluation and failure-threshold state machine from upstream
//! `plugins/platforms/discord/adapter.py` (`_read_websocket_health`, `_liveness_loop`). The raw
//! WebSocket loop in `discord.rs` feeds transport samples here; a healthy REST API cannot prove
//! Gateway DISPATCH events still arrive, so closed sockets, stale heartbeat ACKs, excessive
//! latency and dispatch silence all force a reconnect.

use std::time::{Duration, Instant};

use serde_json::Value;

/// Reasons that mean the transport is confirmed dead (escalate on the first strike).
pub const TERMINAL_HEALTH_REASONS: [&str; 2] = ["socket_closed", "client_closed"];

/// Parsed liveness knobs (`websocket_*` config keys; 0 disables a dimension).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LivenessConfig {
    pub interval_seconds: f64,
    pub failure_threshold: u32,
    pub heartbeat_ack_max_age_seconds: f64,
    pub max_latency_seconds: f64,
    pub event_max_silence_seconds: f64,
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 15.0,
            failure_threshold: 2,
            heartbeat_ack_max_age_seconds: 60.0,
            max_latency_seconds: 30.0,
            event_max_silence_seconds: 14_400.0,
        }
    }
}

impl LivenessConfig {
    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(self.interval_seconds.max(0.001))
    }

    /// The probe starts only when all transport guards are positive (event silence is a
    /// separate dimension and may be disabled with 0 without killing the watchdog).
    pub fn enabled(&self) -> bool {
        self.interval_seconds > 0.0
            && self.failure_threshold > 0
            && self.heartbeat_ack_max_age_seconds > 0.0
            && self.max_latency_seconds > 0.0
    }
}

/// Upstream `_liveness_knob`: a usable value is finite, >= 0 and exact for the cast. Invalid,
/// negative, boolean, NaN/Inf and fractional-int values disable that knob (return 0) after the
/// caller logs a warning; an explicit 0 is silent.
pub fn parse_liveness_f64(value: Option<&Value>, default: f64) -> f64 {
    let Some(value) = value else {
        return default;
    };
    let parsed = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(number) if number.is_finite() && number >= 0.0 => number,
        _ => 0.0,
    }
}

pub fn parse_liveness_u32(value: Option<&Value>, default: u32) -> u32 {
    let Some(value) = value else {
        return default;
    };
    let parsed = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(number)
            if number.is_finite()
                && number >= 0.0
                && number.fract() == 0.0
                && number <= f64::from(u32::MAX) =>
        {
            number as u32
        }
        _ => 0,
    }
}

/// Transport/DISPATCH samples for the current Gateway connection.
#[derive(Debug, Clone, Default)]
pub struct ConnectionHealth {
    pub ready: bool,
    pub client_closed: bool,
    pub socket_open: bool,
    pub last_ack: Option<Instant>,
    pub latency: Option<f64>,
    /// Monotonic stamp of the last parsed DISPATCH frame; `None` = no event yet.
    pub last_dispatch: Option<Instant>,
}

/// Upstream `_read_websocket_health`: current health without making a REST request.
pub fn read_websocket_health(
    health: &ConnectionHealth,
    config: &LivenessConfig,
    now: Instant,
) -> (bool, &'static str) {
    if !health.ready {
        return (false, "not_ready");
    }
    if health.client_closed {
        return (false, "client_closed");
    }
    if !health.socket_open {
        return (false, "socket_closed");
    }
    let Some(last_ack) = health.last_ack else {
        return (false, "ack_unavailable");
    };
    let ack_age = now.saturating_duration_since(last_ack).as_secs_f64();
    if !ack_age.is_finite() || ack_age > config.heartbeat_ack_max_age_seconds {
        return (false, "ack_stale");
    }
    let Some(latency) = health.latency else {
        return (false, "latency_non_finite");
    };
    if !latency.is_finite() {
        return (false, "latency_non_finite");
    }
    if latency > config.max_latency_seconds {
        return (false, "latency_exceeded");
    }
    if config.event_max_silence_seconds > 0.0
        && let Some(last_dispatch) = health.last_dispatch
    {
        let silence = now.saturating_duration_since(last_dispatch).as_secs_f64();
        if silence > config.event_max_silence_seconds {
            return (false, "event_silence");
        }
    }
    (true, "healthy")
}

/// Failure-threshold accumulator for one connection's liveness loop.
#[derive(Debug, Default)]
pub struct WatchdogState {
    failures: u32,
}

impl WatchdogState {
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// Observe one sample. Returns the unhealthy reason when the probe should force a reconnect
    /// (terminal transport reasons on the first strike, soft reasons at `threshold`).
    pub fn observe(
        &mut self,
        healthy: bool,
        reason: &'static str,
        threshold: u32,
    ) -> Option<&'static str> {
        if healthy {
            self.failures = 0;
            return None;
        }
        self.failures = self.failures.saturating_add(1);
        let terminal = TERMINAL_HEALTH_REASONS.contains(&reason);
        if terminal || self.failures >= threshold.max(1) {
            Some(reason)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn healthy_at(now: Instant) -> ConnectionHealth {
        ConnectionHealth {
            ready: true,
            client_closed: false,
            socket_open: true,
            last_ack: Some(now),
            latency: Some(0.05),
            last_dispatch: Some(now),
        }
    }

    #[test]
    fn knobs_parse_strictly_and_disable_invalid_values() {
        assert_eq!(parse_liveness_f64(None, 15.0), 15.0);
        assert_eq!(parse_liveness_f64(Some(&json!(7)), 15.0), 7.0);
        assert_eq!(parse_liveness_f64(Some(&json!("0.5")), 15.0), 0.5);
        assert_eq!(parse_liveness_f64(Some(&json!(0)), 15.0), 0.0);
        for invalid in [json!("15s"), json!(true), json!(-1), json!(null)] {
            assert_eq!(parse_liveness_f64(Some(&invalid), 15.0), 0.0);
        }
        assert_eq!(parse_liveness_u32(Some(&json!(2)), 2), 2);
        assert_eq!(parse_liveness_u32(Some(&json!(2.5)), 2), 0);
        assert_eq!(parse_liveness_u32(Some(&json!(-1)), 2), 0);
        assert_eq!(parse_liveness_u32(Some(&json!(true)), 2), 0);
    }

    #[test]
    fn health_reason_order_matches_upstream() {
        let config = LivenessConfig::default();
        let now = Instant::now();
        let mut health = healthy_at(now);
        assert_eq!(
            read_websocket_health(&health, &config, now),
            (true, "healthy")
        );
        health.ready = false;
        assert_eq!(read_websocket_health(&health, &config, now).1, "not_ready");
        health.ready = true;
        health.client_closed = true;
        assert_eq!(
            read_websocket_health(&health, &config, now).1,
            "client_closed"
        );
        health.client_closed = false;
        health.socket_open = false;
        assert_eq!(
            read_websocket_health(&health, &config, now).1,
            "socket_closed"
        );
        health.socket_open = true;
        health.last_ack = None;
        assert_eq!(
            read_websocket_health(&health, &config, now).1,
            "ack_unavailable"
        );
        health.last_ack = Some(now);
        health.latency = Some(f64::NAN);
        assert_eq!(
            read_websocket_health(&health, &config, now).1,
            "latency_non_finite"
        );
        health.latency = Some(31.0);
        assert_eq!(
            read_websocket_health(&health, &config, now).1,
            "latency_exceeded"
        );
        health.latency = Some(0.1);
        health.last_dispatch = Some(now - Duration::from_secs(10));
        assert_eq!(
            read_websocket_health(&health, &config, now),
            (true, "healthy")
        );
        let strict = LivenessConfig {
            event_max_silence_seconds: 5.0,
            ..config
        };
        assert_eq!(
            read_websocket_health(&health, &strict, now).1,
            "event_silence"
        );
        // Explicit 0 disables event silence without disabling the probe.
        let silent_disabled = LivenessConfig {
            event_max_silence_seconds: 0.0,
            ..config
        };
        assert_eq!(
            read_websocket_health(&health, &silent_disabled, now),
            (true, "healthy")
        );
    }

    #[test]
    fn stale_acks_and_latency_use_injected_time() {
        let now = Instant::now();
        let config = LivenessConfig {
            heartbeat_ack_max_age_seconds: 10.0,
            ..LivenessConfig::default()
        };
        let health = healthy_at(now);
        assert_eq!(
            read_websocket_health(&health, &config, now),
            (true, "healthy")
        );
        assert_eq!(
            read_websocket_health(&health, &config, now + Duration::from_secs(11)).1,
            "ack_stale"
        );
    }

    #[test]
    fn watchdog_escalates_at_threshold_but_terminal_reasons_immediately() {
        let mut watchdog = WatchdogState::default();
        assert_eq!(watchdog.observe(false, "ack_stale", 2), None);
        assert_eq!(watchdog.failures(), 1);
        assert_eq!(watchdog.observe(true, "healthy", 2), None);
        assert_eq!(watchdog.failures(), 0);
        assert_eq!(watchdog.observe(false, "ack_stale", 2), None);
        assert_eq!(watchdog.observe(false, "ack_stale", 2), Some("ack_stale"));
        let mut terminal = WatchdogState::default();
        assert_eq!(
            terminal.observe(false, "socket_closed", 5),
            Some("socket_closed")
        );
    }
}
