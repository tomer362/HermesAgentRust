//! Typed content-free gateway monitoring events.
//!
//! These are the only event shapes the monitoring plane emits: service health, redacted
//! diagnostics and cron execution projections. Field order matches upstream `asdict` wire order;
//! never carry prompts, messages, tool args/results, session history or usage analytics.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const GATEWAY_HEALTH: &str = "gateway_health";
pub const GATEWAY_DIAGNOSTIC: &str = "gateway_diagnostic";
pub const CRON_EXECUTION: &str = "cron_execution";

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_nanos().min(u128::from(u64::MAX)) as u64
        })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayHealthEvent {
    pub name: String,
    #[serde(default)]
    pub gateway_state: Option<String>,
    #[serde(default)]
    pub old_state: Option<String>,
    #[serde(default)]
    pub new_state: Option<String>,
    #[serde(default)]
    pub exit_reason: Option<String>,
    #[serde(default)]
    pub restart_requested: Option<bool>,
    #[serde(default)]
    pub active_agents: u64,
    #[serde(default)]
    pub gateway_busy: bool,
    #[serde(default)]
    pub gateway_drainable: bool,
    #[serde(default)]
    pub platform_count: u64,
    #[serde(default)]
    pub fatal_platform_count: u64,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub install_id: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub supervision_mode: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default = "now_ns")]
    pub ts_ns: u64,
}

impl GatewayHealthEvent {
    pub fn to_dict(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| Value::Object(Map::new()));
        if let Some(object) = value.as_object_mut() {
            object.insert("event".into(), json!(GATEWAY_HEALTH));
        }
        value
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayDiagnosticEvent {
    pub name: String,
    pub subsystem: String,
    #[serde(default = "default_unknown")]
    pub error_class: String,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub old_state: Option<String>,
    #[serde(default)]
    pub new_state: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default = "default_warning")]
    pub severity: String,
    #[serde(default = "now_ns")]
    pub ts_ns: u64,
    #[serde(default)]
    pub source_logger: Option<String>,
}

fn default_unknown() -> String {
    "unknown".to_owned()
}

fn default_warning() -> String {
    "warning".to_owned()
}

impl GatewayDiagnosticEvent {
    pub fn to_dict(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| Value::Object(Map::new()));
        if let Some(object) = value.as_object_mut() {
            object.insert("event".into(), json!(GATEWAY_DIAGNOSTIC));
        }
        value
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CronExecutionEvent {
    pub status: String,
    pub job_key: String,
    #[serde(default = "default_unknown")]
    pub source: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub delivery_outcome: Option<String>,
    #[serde(default)]
    pub error_class: Option<String>,
    #[serde(default = "now_ns")]
    pub ts_ns: u64,
}

impl CronExecutionEvent {
    pub fn to_dict(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| Value::Object(Map::new()));
        if let Some(object) = value.as_object_mut() {
            object.insert("event".into(), json!(CRON_EXECUTION));
        }
        value
    }
}

/// The event kind of a raw payload, or `"unknown"` when absent/malformed.
pub fn event_kind(event: &Value) -> &str {
    event
        .get("event")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("unknown")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialized_shapes_are_content_free_and_match_upstream_keys() {
        let health = GatewayHealthEvent {
            name: "gateway.health_snapshot".into(),
            gateway_state: Some("running".into()),
            active_agents: 2,
            pid: Some(4242),
            ts_ns: 7,
            ..GatewayHealthEvent {
                name: String::new(),
                gateway_state: None,
                old_state: None,
                new_state: None,
                exit_reason: None,
                restart_requested: None,
                active_agents: 0,
                gateway_busy: false,
                gateway_drainable: false,
                platform_count: 0,
                fatal_platform_count: 0,
                profile: None,
                install_id: None,
                version: None,
                supervision_mode: None,
                pid: None,
                ts_ns: 0,
            }
        };
        let value = health.to_dict();
        assert_eq!(value["event"], GATEWAY_HEALTH);
        assert_eq!(value["name"], "gateway.health_snapshot");
        assert_eq!(value["active_agents"], 2);
        assert_eq!(value["ts_ns"], 7);
        assert!(value.get("prompt").is_none());

        let diagnostic = GatewayDiagnosticEvent {
            name: "platform.fatal".into(),
            subsystem: "platform.slack".into(),
            error_class: "auth_failed".into(),
            error_code: None,
            platform: Some("slack".into()),
            old_state: None,
            new_state: None,
            profile: None,
            version: None,
            severity: "error".into(),
            ts_ns: 1,
            source_logger: None,
        };
        assert_eq!(diagnostic.to_dict()["event"], GATEWAY_DIAGNOSTIC);
        let cron = CronExecutionEvent {
            status: "failed".into(),
            job_key: "sha256:abc".into(),
            source: "builtin".into(),
            duration_ms: Some(5),
            delivery_outcome: None,
            error_class: Some("timeout".into()),
            ts_ns: 1,
        };
        assert_eq!(cron.to_dict()["event"], CRON_EXECUTION);
    }
}
