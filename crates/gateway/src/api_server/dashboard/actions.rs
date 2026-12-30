//! Bounded dashboard background-action status tracking (`GET /api/actions/{name}/status`).
//!
//! Upstream spawns CLI subprocesses and tails per-action log files. This port keeps a bounded
//! in-memory record per known diagnostic action (doctor, security-audit, prompt-size, dump,
//! config-migrate): one active entry per action name, at most 16 retained actions, at most 400
//! output lines / 2000 chars per line, all redacted before storage and status responses.
//! Action POST handlers still run their bounded local work inline (no detached CLI processes)
//! and expose the resulting status through this route.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::super::GatewayState;
use super::json_error;
use super::redact::redact_bounded_line;

const MAX_ACTIONS: usize = 16;
const MAX_LINES: usize = 400;
const MAX_LINE_CHARS: usize = 2000;
const DEFAULT_STATUS_LINES: usize = 200;
const MAX_STATUS_LINES: usize = 2000;

/// Fixed action names this bounded port can report.
pub(super) const KNOWN_ACTIONS: [&str; 6] = [
    "doctor",
    "security-audit",
    "prompt-size",
    "dump",
    "config-migrate",
    "computer-use-grant",
];

#[derive(Clone, Debug)]
struct ActionRecord {
    running: bool,
    exit_code: Option<i32>,
    pid: Option<u32>,
    started_at: f64,
    finished_at: Option<f64>,
    lines: Vec<String>,
}

impl ActionRecord {
    fn to_json(&self, name: &str, max_lines: usize) -> Value {
        let start = self.lines.len().saturating_sub(max_lines);
        json!({
            "name": name,
            "running": self.running,
            "exit_code": self.exit_code,
            "pid": self.pid,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "lines": self.lines[start..],
        })
    }
}

#[derive(Default)]
pub(super) struct ActionStore {
    records: Mutex<BTreeMap<String, ActionRecord>>,
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn bounded_lines(lines: &[String]) -> Vec<String> {
    let start = lines.len().saturating_sub(MAX_LINES);
    lines[start..]
        .iter()
        .map(|line| redact_bounded_line(line, MAX_LINE_CHARS))
        .collect()
}

impl ActionStore {
    /// Mark `name` as running; evicts the oldest finished action if the bounded map is full.
    pub(super) fn begin(&self, name: &str) {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !records.contains_key(name) && records.len() >= MAX_ACTIONS {
            if let Some(oldest) = records
                .iter()
                .filter(|(_, record)| !record.running)
                .min_by(|left, right| left.1.started_at.total_cmp(&right.1.started_at))
                .map(|(key, _)| key.clone())
            {
                records.remove(&oldest);
            } else if let Some(oldest) = records
                .iter()
                .min_by(|left, right| left.1.started_at.total_cmp(&right.1.started_at))
                .map(|(key, _)| key.clone())
            {
                records.remove(&oldest);
            }
        }
        records.insert(
            name.to_owned(),
            ActionRecord {
                running: true,
                exit_code: None,
                pid: None,
                started_at: now_epoch(),
                finished_at: None,
                lines: Vec::new(),
            },
        );
    }

    /// Complete `name` with redacted/bounded output lines and a deterministic exit code.
    pub(super) fn finish(&self, name: &str, exit_code: i32, lines: &[String]) {
        let now = now_epoch();
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let started_at = records
            .get(name)
            .map(|record| record.started_at)
            .unwrap_or(now);
        records.insert(
            name.to_owned(),
            ActionRecord {
                running: false,
                exit_code: Some(exit_code),
                pid: None,
                started_at,
                finished_at: Some(now),
                lines: bounded_lines(lines),
            },
        );
    }

    pub(super) fn has_record(&self, name: &str) -> bool {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(name)
    }

    pub(super) fn status(&self, name: &str, max_lines: usize) -> Option<Value> {
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        records
            .get(name)
            .map(|record| record.to_json(name, max_lines))
    }
}

fn valid_action_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

/// `GET /api/actions/{name}/status?lines=200`.
pub(super) async fn status_route(
    State(state): State<GatewayState>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_action_name(&name)
        || (!KNOWN_ACTIONS.contains(&name.as_str()) && !state.dashboard.actions().has_record(&name))
    {
        return json_error(StatusCode::NOT_FOUND, format!("Unknown action: {name}"));
    }
    let max_lines = match query.get("lines") {
        None => DEFAULT_STATUS_LINES,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(value) => value.clamp(1, MAX_STATUS_LINES),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "lines must be an integer"),
        },
    };
    match state.dashboard.actions().status(&name, max_lines) {
        Some(mut payload) => {
            if payload["running"] == json!(false) && payload["exit_code"].is_null() {
                payload["started_at"] = Value::Null;
                payload["finished_at"] = Value::Null;
            }
            Json(payload).into_response()
        }
        None => Json(json!({
            "name": name,
            "running": false,
            "exit_code": null,
            "pid": null,
            "started_at": null,
            "finished_at": null,
            "lines": [],
        }))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_bounds_and_redacts_action_history() {
        let store = ActionStore::default();
        store.begin("doctor");
        let lines: Vec<String> = (0..(MAX_LINES + 25))
            .map(|index| {
                if index == 0 {
                    "token sk-De2fDe2fDe2fDe2fDe2fDe2f".to_owned()
                } else {
                    format!("line {index}")
                }
            })
            .collect();
        store.finish("doctor", 0, &lines);
        let status = store.status("doctor", 5000).unwrap();
        assert_eq!(status["running"], json!(false));
        assert_eq!(status["exit_code"], json!(0));
        let stored = status["lines"].as_array().unwrap();
        assert_eq!(stored.len(), MAX_LINES);
        assert!(!status.to_string().contains("sk-De2f"));
        for index in 0..(MAX_ACTIONS + 5) {
            store.begin(&format!("action-{index}"));
            store.finish(&format!("action-{index}"), 0, &["ok".to_owned()]);
        }
        assert!(store.status("doctor", 10).is_none());
    }
}
