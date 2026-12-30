//! Shared-metrics consent and fire-and-forget client reports (`shared_metrics.*`).
//!
//! Consent lives in the profile's raw `config.yaml` (`telemetry.shared_metrics.enabled` /
//! `.send` / `.offer_version`) with upstream's `{enabled, send, decided, reask}` reading. Events
//! route through an injectable [`SharedMetricsBackend`] seam (default no-op; no network I/O);
//! onboarding latches and the desktop daily/long-frame day latches are durable files under
//! `<profile>/telemetry/shared_metrics/`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::path::Path;

use chrono::{Duration, NaiveDate, Utc};
use hermes_config::document::set_text;
use hermes_config::profile_config::{read_config, write_config_text};
use serde_json::{Map, Value, json};

use crate::files;
use crate::protocol::{RpcError, refusal_detail};

pub const OFFER_VERSION: i64 = 2;
const FRICTION_DAILY_CAP: u32 = 50;
const MAX_SEEN_LAUNCHES: usize = 64;
const DAILY_REPORT_WINDOW_DAYS: i64 = 8;

/// Injectable shared-metrics sink. The default discards every event (the port never uploads).
pub trait SharedMetricsBackend: Send + Sync {
    fn record(&self, _profile_root: &Path, _event: &str, _payload: &Value) {}
}

pub(crate) struct NoopSharedMetricsBackend;

impl SharedMetricsBackend for NoopSharedMetricsBackend {}

/// Process-local latches for the fire-and-forget reports (bounded).
#[derive(Default)]
pub(crate) struct SharedMetricsState {
    seen_launches: VecDeque<String>,
    feature_use: HashSet<(String, String, String)>,
    daily_counts: HashMap<(String, String, String), u32>,
}

fn raw_config(profile_root: &Path) -> Value {
    let text = read_config(profile_root).unwrap_or_default();
    hermes_config::document::parse_document(text.trim_start_matches('\u{feff}'))
        .unwrap_or(Value::Null)
}

fn section(config: &Value) -> Option<&Map<String, Value>> {
    config
        .get("telemetry")
        .and_then(|telemetry| telemetry.get("shared_metrics"))
        .and_then(Value::as_object)
}

pub(crate) fn consent_state(config: &Value) -> Value {
    let section = section(config);
    let enabled = section
        .and_then(|section| section.get("enabled"))
        .is_some_and(|value| value.as_bool() == Some(true));
    let send = enabled
        && section
            .and_then(|section| section.get("send"))
            .is_some_and(|value| value.as_bool() == Some(true));
    let answered = section
        .is_some_and(|section| section.contains_key("enabled") || section.contains_key("send"));
    let offer_version = section
        .and_then(|section| section.get("offer_version"))
        .and_then(Value::as_i64);
    let reask = answered && !enabled && offer_version != Some(OFFER_VERSION);
    json!({
        "enabled": enabled,
        "send": send,
        "decided": answered && !reask,
        "reask": reask,
    })
}

fn enabled_for(profile_root: &Path) -> bool {
    consent_state(&raw_config(profile_root))
        .get("enabled")
        .and_then(Value::as_bool)
        == Some(true)
}

fn purge_opt_out_state(profile_root: &Path) {
    let base = profile_root.join("telemetry").join("shared_metrics");
    for name in ["desktop_onboarding", "pending_installs", "pending_updates"] {
        let _ = std::fs::remove_dir_all(base.join(name));
    }
}

fn write_consent(profile_root: &Path, enabled: bool, send: bool) -> Result<Value, RpcError> {
    let text = read_config(profile_root)
        .map_err(|error| refusal_detail("config_write_error", format!("{error:#}"), None, None))?;
    let mut updated = text.trim_start_matches('\u{feff}').to_owned();
    for (key, value) in [
        ("telemetry.shared_metrics.enabled", Value::Bool(enabled)),
        (
            "telemetry.shared_metrics.send",
            Value::Bool(enabled && send),
        ),
        (
            "telemetry.shared_metrics.offer_version",
            json!(OFFER_VERSION),
        ),
    ] {
        updated = set_text(&updated, key, &value, true).map_err(|error| {
            refusal_detail("config_write_error", format!("{error:#}"), None, None)
        })?;
    }
    write_config_text(profile_root, &updated)
        .map_err(|error| refusal_detail("config_write_error", format!("{error:#}"), None, None))?;
    Ok(consent_state(&raw_config(profile_root)))
}

fn day_is_valid(day: &str) -> Option<NaiveDate> {
    let parsed = NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d").ok()?;
    let today = Utc::now().date_naive();
    let oldest = today - Duration::days(DAILY_REPORT_WINDOW_DAYS);
    (parsed >= oldest && parsed <= today).then_some(parsed)
}

fn latched_day(profile_root: &Path, file: &str, day: &str) -> Result<bool, String> {
    let path = profile_root
        .join("telemetry")
        .join("shared_metrics")
        .join(file);
    let mut days: Vec<String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default();
    if days.iter().any(|existing| existing == day) {
        return Ok(true);
    }
    days.push(day.to_owned());
    days.sort();
    days.dedup();
    let bytes = serde_json::to_vec(&days).map_err(|error| error.to_string())?;
    files::atomic_replace(&path, &bytes).map_err(|error| error.to_string())?;
    Ok(false)
}

fn claim_onboarding(profile_root: &Path, step: &str, event: &str) -> bool {
    let safe = |text: &str| {
        let text = text.trim().to_ascii_lowercase();
        (!text.is_empty()
            && text.len() <= 64
            && text
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-')))
        .then_some(text)
    };
    let (Some(step), Some(event)) = (safe(step), safe(event)) else {
        return false;
    };
    let dir = profile_root
        .join("telemetry")
        .join("shared_metrics")
        .join("desktop_onboarding");
    let path = dir.join(format!("{step}.{event}"));
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .is_ok()
}

fn word(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn bounded_word(params: &Map<String, Value>, key: &str) -> String {
    word(params, key).chars().take(64).collect()
}

fn number(params: &Map<String, Value>, key: &str) -> Option<f64> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn claim_daily(state: &mut SharedMetricsState, profile_root: &Path, key: &str) -> bool {
    let day = Utc::now().date_naive().to_string();
    let profile = profile_root.to_string_lossy().into_owned();
    let slot = (profile, day, key.to_owned());
    let count = state.daily_counts.entry(slot).or_insert(0);
    if *count >= FRICTION_DAILY_CAP {
        return false;
    }
    *count += 1;
    true
}

pub(crate) fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
    state: &mut SharedMetricsState,
    backend: &dyn SharedMetricsBackend,
) -> Result<Value, RpcError> {
    match method {
        "shared_metrics.status" => Ok(consent_state(&raw_config(profile_root))),
        "shared_metrics.set" => {
            let enabled = params.get("enabled") == Some(&Value::Bool(true));
            let send = enabled && params.get("send").and_then(Value::as_bool) == Some(true);
            let first_run = params.get("first_run").and_then(Value::as_bool) == Some(true);
            let previous = enabled_for(profile_root);
            let result = write_consent(profile_root, enabled, send)?;
            if !enabled {
                purge_opt_out_state(profile_root);
            }
            if first_run && enabled {
                let config = raw_config(profile_root);
                let provider = config
                    .pointer("/model/provider")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                backend.record(
                    profile_root,
                    "setup_completed",
                    &json!({"surface": "desktop", "provider": provider, "previous_enabled": previous}),
                );
            }
            Ok(result)
        }
        "shared_metrics.desktop_daily" | "shared_metrics.desktop_long_frames" => {
            if !enabled_for(profile_root) {
                return Ok(json!({"recorded": false}));
            }
            let Some(day) = params
                .get("day")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|day| !day.is_empty())
            else {
                return Ok(json!({"recorded": false}));
            };
            if day_is_valid(day).is_none() {
                return Ok(json!({"recorded": true}));
            }
            let file = if method == "shared_metrics.desktop_daily" {
                "desktop_daily_reported.json"
            } else {
                "desktop_long_frames_reported.json"
            };
            let already = match latched_day(profile_root, file, day) {
                Ok(already) => already,
                Err(_) => return Ok(json!({"recorded": false})),
            };
            if !already {
                let event = if method == "shared_metrics.desktop_daily" {
                    "desktop_daily"
                } else {
                    "desktop_long_frames"
                };
                backend.record(profile_root, event, &json!({"day": day, "latched": false}));
            }
            Ok(json!({"recorded": true}))
        }
        "shared_metrics.slash_command" => {
            if enabled_for(profile_root) {
                backend.record(
                    profile_root,
                    "slash_command",
                    &json!({
                        "command": bounded_word(params, "command"),
                        "surface": "tui",
                    }),
                );
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.startup_latency" => {
            if !enabled_for(profile_root) {
                return Ok(json!({"ok": true}));
            }
            let elapsed = number(params, "elapsed_ms");
            let surface = match params.get("surface").and_then(Value::as_str) {
                Some("desktop_attach") => Some("desktop_attach"),
                Some("tui") => Some("tui"),
                _ => None,
            };
            if let (Some(elapsed), Some(surface)) = (elapsed, surface) {
                let launch_id = params
                    .get("launch_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                let dup =
                    launch_id.is_some_and(|id| state.seen_launches.iter().any(|seen| seen == id));
                if !dup {
                    if let Some(id) = launch_id {
                        if state.seen_launches.len() >= MAX_SEEN_LAUNCHES {
                            state.seen_launches.pop_front();
                        }
                        state.seen_launches.push_back(id.to_owned());
                    }
                    backend.record(
                        profile_root,
                        "startup_latency",
                        &json!({
                            "surface": surface,
                            "elapsed_ms": elapsed,
                            "launch_id": launch_id,
                        }),
                    );
                }
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.update_run" => {
            if enabled_for(profile_root) {
                let outcome = match bounded_word(params, "outcome").as_str() {
                    "success" | "failed" | "noop" | "refused" => bounded_word(params, "outcome"),
                    _ => "other".to_owned(),
                };
                let failed_stage = bounded_word(params, "failed_stage");
                backend.record(
                    profile_root,
                    "update_run",
                    &json!({
                        "outcome": outcome,
                        "failed_stage": if failed_stage.is_empty() { Value::Null } else { json!(failed_stage) },
                        "mechanism": bounded_word(params, "mechanism"),
                        "duration_ms": number(params, "duration_ms"),
                        "from_commit_date": number(params, "from_commit_date"),
                    }),
                );
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.desktop_feature_use" => {
            if enabled_for(profile_root) {
                let area = bounded_word(params, "area");
                let day = Utc::now().date_naive().to_string();
                let key = (
                    profile_root.to_string_lossy().into_owned(),
                    day,
                    if area.is_empty() {
                        "other".to_owned()
                    } else {
                        area.clone()
                    },
                );
                if state.feature_use.insert(key) {
                    backend.record(
                        profile_root,
                        "desktop_feature_use",
                        &json!({"area": if area.is_empty() { "other" } else { area.as_str() }}),
                    );
                }
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.desktop_friction" => {
            if enabled_for(profile_root) {
                let kind = bounded_word(params, "kind");
                let detail = bounded_word(params, "detail");
                if !kind.is_empty()
                    && claim_daily(state, profile_root, &format!("friction:{kind}:{detail}"))
                {
                    backend.record(
                        profile_root,
                        "desktop_friction",
                        &json!({"kind": kind, "detail": detail}),
                    );
                }
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.desktop_onboarding" => {
            if enabled_for(profile_root) {
                let step = bounded_word(params, "step");
                let event = bounded_word(params, "event");
                if claim_onboarding(profile_root, &step, &event) {
                    backend.record(
                        profile_root,
                        "desktop_onboarding",
                        &json!({"step": step, "event": event}),
                    );
                }
            }
            Ok(json!({"ok": true}))
        }
        "shared_metrics.desktop_dislike" => {
            if enabled_for(profile_root) {
                let signal = bounded_word(params, "signal");
                if !signal.is_empty()
                    && claim_daily(state, profile_root, &format!("dislike:{signal}"))
                {
                    backend.record(
                        profile_root,
                        "desktop_dislike",
                        &json!({
                            "signal": signal,
                            "target": bounded_word(params, "target"),
                            "setting": params
                                .get("setting")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty()),
                        }),
                    );
                }
            }
            Ok(json!({"ok": true}))
        }
        _ => Err(RpcError::new(
            crate::protocol::METHOD_NOT_FOUND,
            crate::protocol::unknown_method_message(method),
        )),
    }
}
