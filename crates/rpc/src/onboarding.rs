//! Onboarding RPCs (`onboarding.state`, `onboarding.set_run`, `onboarding.start`,
//! `onboarding.skip`).
//!
//! `onboarding.run` / `onboarding.step` / `onboarding.seen.profile_build_offered` live in the
//! profile's `config.yaml`; active chat runs reuse the shared `setup_beat` onboarding records
//! under `<profile>/onboarding/session-*.json`. This port serves one profile root, so the launch
//! profile is the root profile; opening-turn submission and free-tier trial claims are not ported.

use std::fs;
use std::path::{Path, PathBuf};

use hermes_tools::setup_beat::{self, Facts, OnboardingRecord};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;
use crate::settings;

const PROFILE_BUILD_FLAG: &str = "profile_build_offered";
const E_INVALID: i32 = 4002;
const E_ONBOARDING: i32 = 5077;

fn bool_at(profile_root: &Path, key: &str) -> Option<bool> {
    settings::get_value(profile_root, key).and_then(|value| value.as_bool())
}

fn string_at(profile_root: &Path, key: &str) -> Option<String> {
    settings::get_value(profile_root, key).and_then(|value| value.as_str().map(str::to_owned))
}

fn fresh_install(profile_root: &Path) -> bool {
    !profile_root.join("config.yaml").exists()
        && !profile_root.join("sessions.sqlite3").exists()
        && !profile_root.join(".env").exists()
        && !profile_root.join("auth.json").exists()
}

fn should_run(profile_root: &Path, assume_fresh: bool) -> bool {
    match bool_at(profile_root, "onboarding.run") {
        Some(value) => value,
        None => assume_fresh || fresh_install(profile_root),
    }
}

fn eligible(profile_root: &Path) -> bool {
    crate::host::any_provider_configured(profile_root)
}

fn onboarding_dir(profile_root: &Path) -> PathBuf {
    profile_root.join("onboarding")
}

fn active_record(profile_root: &Path) -> Option<(String, OnboardingRecord)> {
    let dir = onboarding_dir(profile_root);
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(String, OnboardingRecord)> = None;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(stem) = name
            .strip_prefix("session-")
            .and_then(|rest| rest.strip_suffix(".json"))
        else {
            continue;
        };
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<OnboardingRecord>(&text) else {
            continue;
        };
        if !record.is_active() {
            continue;
        }
        let session_id = stem.to_owned();
        let replace = best.as_ref().is_none_or(|(_, current)| {
            record.updated_at >= current.updated_at && record.started_at >= current.started_at
        });
        if replace {
            best = Some((session_id, record));
        }
    }
    best
}

fn run_state(profile_root: &Path, assume_fresh: bool, sessionless: bool) -> Value {
    let run = should_run(profile_root, assume_fresh);
    let provider_configured = eligible(profile_root);
    let active = active_record(profile_root);
    let session_id = active.as_ref().map(|(id, _)| id.clone());
    let run_id = active.as_ref().map(|(_, record)| record.run_id.clone());
    if sessionless {
        let step = string_at(profile_root, "onboarding.step")
            .filter(|step| step == "preferences" || step == "model");
        json!({
            "run": run,
            "eligible": provider_configured,
            "session_id": session_id,
            "run_id": run_id,
            "step": step.clone().unwrap_or_else(|| "preferences".to_owned()),
            "started": step.is_some(),
        })
    } else {
        json!({
            "run": run,
            "eligible": provider_configured,
            "session_id": session_id,
            "run_id": run_id,
        })
    }
}

pub(crate) fn state(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let assume_fresh = params
        .get("assume_fresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sessionless = params
        .get("sessionless")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if sessionless {
        let _ = setup_beat::retire_conversational_runs(profile_root);
    }
    Ok(run_state(profile_root, assume_fresh, sessionless))
}

pub(crate) fn set_run(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let run = match params.get("run") {
        Some(Value::Bool(value)) => *value,
        _ => {
            return Err(RpcError::new(
                E_INVALID,
                "onboarding.set_run requires a boolean 'run'",
            ));
        }
    };
    let sessionless = params
        .get("sessionless")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mark_profile_offered = params
        .get("mark_profile_offered")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let restart = params
        .get("restart")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let step = match params.get("step").and_then(Value::as_str) {
        Some(step) if step == "preferences" || step == "model" => Some(step.to_owned()),
        Some(other) => {
            return Err(RpcError::new(
                E_ONBOARDING,
                format!("Unknown setup step: {other}"),
            ));
        }
        None => None,
    };
    let current_run = bool_at(profile_root, "onboarding.run");
    if run && (sessionless || step.is_some()) && current_run == Some(false) && !restart {
        return Ok(run_state(profile_root, false, sessionless));
    }
    if let Err(error) = settings::set_value(profile_root, "onboarding.run", &json!(run)) {
        return Err(RpcError::new(E_ONBOARDING, error));
    }
    if let Some(step) = step.as_deref() {
        if let Err(error) = settings::set_value(profile_root, "onboarding.step", &json!(step)) {
            return Err(RpcError::new(E_ONBOARDING, error));
        }
    } else if sessionless && run && !restart {
        let saved = string_at(profile_root, "onboarding.step")
            .filter(|step| step == "preferences" || step == "model")
            .unwrap_or_else(|| "preferences".to_owned());
        if let Err(error) = settings::set_value(profile_root, "onboarding.step", &json!(saved)) {
            return Err(RpcError::new(E_ONBOARDING, error));
        }
    }
    if mark_profile_offered
        && let Err(error) = settings::set_value(
            profile_root,
            &format!("onboarding.seen.{PROFILE_BUILD_FLAG}"),
            &json!(true),
        )
    {
        return Err(RpcError::new(E_ONBOARDING, error));
    }
    Ok(run_state(profile_root, false, sessionless))
}

/// Result of planning `onboarding.start` before the server creates/adopts the live session.
pub(crate) struct StartPlan {
    pub stored_session_id: Option<String>,
    pub resumed: bool,
    pub run_id: String,
    pub stale_sessions: Vec<String>,
}

/// Decide whether `onboarding.start` can resume an active chat or needs the server to create one.
/// Returns `(plan, locale)`.
pub(crate) fn plan_start(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> (StartPlan, Option<String>) {
    let rerun = params
        .get("rerun")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fresh_launch = params
        .get("fresh_launch")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let active = active_record(profile_root);
    let locale = params
        .get("locale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|locale| !locale.is_empty())
        .map(str::to_owned);
    if let Some((session_id, record)) = active {
        if !rerun && !fresh_launch {
            return (
                StartPlan {
                    stored_session_id: Some(session_id),
                    resumed: true,
                    run_id: record.run_id,
                    stale_sessions: Vec::new(),
                },
                locale,
            );
        }
        let stale = vec![session_id];
        return (
            StartPlan {
                stored_session_id: None,
                resumed: false,
                run_id: String::new(),
                stale_sessions: stale,
            },
            locale,
        );
    }
    (
        StartPlan {
            stored_session_id: None,
            resumed: false,
            run_id: String::new(),
            stale_sessions: Vec::new(),
        },
        locale,
    )
}

pub(crate) fn record_started(
    profile_root: &Path,
    session_id: &str,
    locale: Option<&str>,
) -> Result<String, RpcError> {
    let mut facts = Facts::for_this_machine();
    facts.locale = locale.map(str::to_owned);
    let record = setup_beat::start_onboarding(profile_root, session_id, facts)
        .map_err(|error| RpcError::new(5078, format!("onboarding.start failed: {error}")))?;
    settings::set_value(profile_root, "onboarding.run", &json!(true))
        .map_err(|error| RpcError::new(E_ONBOARDING, error))?;
    Ok(record.run_id)
}

pub(crate) fn retire_session(profile_root: &Path, session_id: &str) {
    let _ = setup_beat::end_onboarding(profile_root, session_id);
}

pub(crate) fn skip(profile_root: &Path, stored_session_id: &str) -> Result<Value, RpcError> {
    if setup_beat::load_record(profile_root, stored_session_id).is_none() {
        return Ok(json!({"skipped": false}));
    }
    let record = setup_beat::end_onboarding(profile_root, stored_session_id)
        .map_err(|error| RpcError::new(E_ONBOARDING, error))?;
    let skipped =
        record.phase == setup_beat::PHASE_SKIPPED || record.ended_by.as_deref() == Some("skipped");
    if skipped {
        let _ = settings::set_value(profile_root, "onboarding.run", &json!(false));
    }
    Ok(json!({"skipped": skipped}))
}
