//! Prompt admission controls: `prompt.receipt`, `prompt.cancel`, `prompt.resolve_unknown`,
//! `prompt.steer_queued` and `prompt.replace_queued`, plus the durable ledger helpers used by
//! `prompt.submit` and producer methods.
//!
//! The ledger lives in `sessions.sqlite3` (`hermes_sqlite::prompt_admissions`). Legacy
//! `prompt.submit` keeps its exact `{"status":"streaming"|"queued"}` result shape; when a caller
//! supplies `submission_id`/`input_id`, that request id also names the admission so it can be
//! addressed by these controls. Live resume snapshots and completion events expose the
//! admission id too.

use std::path::Path;

use hermes_sqlite::{
    NewPromptAdmission, PromptAdmissionError, PromptAdmissionRow, admit_prompt,
    cancel_prompt_admission, find_prompt_admission, mark_prompt_admission_unknown_if_foreign,
    next_prompt_generation, prompt_admission, settle_prompt_admission, settle_prompt_steers,
    start_prompt_admission, steer_prompt_admission,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::{RpcError, refusal, refusal_detail};
use crate::server::{RpcServer, lock};

const E_ADMISSIONS: i32 = 5007;

fn map_admission_error(error: PromptAdmissionError) -> RpcError {
    match error {
        PromptAdmissionError::Conflict => refusal("admission_conflict"),
        PromptAdmissionError::NotFound => refusal("not_found"),
        PromptAdmissionError::AdmissionStarted => refusal("admission_started"),
        PromptAdmissionError::QueueFull => refusal("queue_full"),
        PromptAdmissionError::SessionIdle => refusal("session_idle"),
        PromptAdmissionError::Invalid(message) => {
            refusal_detail("invalid_params", message, None, None)
        }
        PromptAdmissionError::Store(error) => RpcError::new(E_ADMISSIONS, error.to_string()),
    }
}

fn required_string(params: &Map<String, Value>, key: &str) -> Result<String, RpcError> {
    match params.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some(key),
            None,
        )),
    }
}

pub(crate) fn profile_name(profile_root: &Path) -> String {
    if profile_root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
    {
        return profile_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default")
            .to_owned();
    }
    "default".to_owned()
}

pub(crate) fn payload_for_text(text: &str) -> String {
    json!({"text": text}).to_string()
}

pub(crate) fn next_generation(root: &Path, session_id: &str) -> Result<i64, RpcError> {
    next_prompt_generation(root, session_id).map_err(map_admission_error)
}

/// Record one `prompt.submit` admission. Returns `(row, created)`; an exact request/payload
/// retry returns the existing row with `created = false`.
pub(crate) fn admit_submission(
    root: &Path,
    owner_epoch: i64,
    owner_instance: &str,
    session_id: &str,
    profile: &str,
    request_id: &str,
    admission_id: &str,
    text: &str,
    status: &str,
    generation: Option<i64>,
) -> Result<(PromptAdmissionRow, bool), RpcError> {
    let payload = payload_for_text(text);
    admit_prompt(
        root,
        NewPromptAdmission {
            admission_id,
            request_id,
            session_id,
            profile_name: profile,
            payload: &payload,
            status,
            outcome: None,
            owner_epoch,
            owner_instance: if status == "started" {
                Some(owner_instance)
            } else {
                None
            },
            generation,
            replaces_admission_id: None,
        },
    )
    .map_err(map_admission_error)
}

/// Record an immediately-terminal submission outcome (for example a legacy steered prompt).
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_terminal(
    root: &Path,
    owner_epoch: i64,
    owner_instance: &str,
    session_id: &str,
    profile: &str,
    request_id: &str,
    admission_id: &str,
    text: &str,
    outcome: &str,
    generation: Option<i64>,
) -> Result<(PromptAdmissionRow, bool), RpcError> {
    let payload = payload_for_text(text);
    admit_prompt(
        root,
        NewPromptAdmission {
            admission_id,
            request_id,
            session_id,
            profile_name: profile,
            payload: &payload,
            status: "terminal",
            outcome: Some(outcome),
            owner_epoch,
            owner_instance: Some(owner_instance),
            generation,
            replaces_admission_id: None,
        },
    )
    .map_err(map_admission_error)
}

fn normalized_row(
    root: &Path,
    admission_id: &str,
    current_instance: &str,
) -> Result<Option<PromptAdmissionRow>, RpcError> {
    let Some(row) = prompt_admission(root, admission_id).map_err(map_admission_error)? else {
        return Ok(None);
    };
    if row.status == "started" && row.owner_instance.as_deref() != Some(current_instance) {
        return mark_prompt_admission_unknown_if_foreign(root, admission_id, current_instance)
            .map_err(map_admission_error);
    }
    Ok(Some(row))
}

pub(crate) fn receipt_value(
    row: &PromptAdmissionRow,
    authority_epoch: i64,
    include_result: bool,
) -> Value {
    let (status, outcome) =
        if row.status == "terminal" && row.outcome.as_deref() == Some("steering") {
            ("started", Value::Null)
        } else {
            (row.status.as_str(), json!(row.outcome))
        };
    let mut out = json!({
        "admission_id": row.admission_id,
        "ref": {
            "profile_id": row.profile_name,
            "session_id": row.session_id,
        },
        "sequence": row.seq,
        "status": status,
        "outcome": outcome,
        "authority_epoch": authority_epoch,
        "execution_generation": row.generation,
    });
    if include_result
        && row.status == "terminal"
        && row.outcome.as_deref() != Some("steering")
        && let Some(result) = row
            .result_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    {
        out["result"] = result;
        out["usage"] = row
            .usage_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_else(|| json!({}));
    }
    out
}

pub(crate) fn admission_by_request(
    root: &Path,
    session_id: &str,
    request_id: &str,
) -> Result<Option<PromptAdmissionRow>, RpcError> {
    find_prompt_admission(root, session_id, request_id).map_err(map_admission_error)
}

pub(crate) fn settle(
    root: &Path,
    admission_id: &str,
    outcome: &str,
    result: Option<&Value>,
    usage: Option<&Value>,
) -> Result<bool, RpcError> {
    let result_json = result.map(Value::to_string);
    let usage_json = usage.map(Value::to_string);
    settle_prompt_admission(
        root,
        admission_id,
        outcome,
        result_json.as_deref(),
        usage_json.as_deref(),
    )
    .map_err(map_admission_error)
}

pub(crate) fn settle_steers(
    root: &Path,
    session_id: &str,
    generation: i64,
    completed: bool,
) -> Result<usize, RpcError> {
    settle_prompt_steers(root, session_id, generation, completed).map_err(map_admission_error)
}

pub(crate) fn start_queued(
    root: &Path,
    admission_id: &str,
    generation: i64,
    owner_epoch: i64,
    owner_instance: &str,
) -> Result<Option<PromptAdmissionRow>, RpcError> {
    start_prompt_admission(root, admission_id, generation, owner_epoch, owner_instance)
        .map_err(map_admission_error)
}

pub(crate) fn cancel_queued(
    root: &Path,
    admission_id: &str,
) -> Result<Option<PromptAdmissionRow>, RpcError> {
    cancel_prompt_admission(root, admission_id).map_err(map_admission_error)
}

fn text_from_payload(row: &PromptAdmissionRow) -> String {
    serde_json::from_str::<Value>(&row.payload)
        .ok()
        .and_then(|value| value.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

fn replacement_id(old_id: &str, submission_id: &str) -> String {
    if submission_id != old_id {
        return submission_id.to_owned();
    }
    let digest = Sha256::digest(format!("{old_id}\0{submission_id}").as_bytes());
    format!(
        "replace_{}",
        digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn emit_cancelled_completion(server: &RpcServer, session_id: &str, admission_id: &str) {
    server.emit(
        session_id,
        "message.complete",
        Some(json!({
            "text": "",
            "content": "",
            "status": "interrupted",
            "admission_id": admission_id,
            "outcome": "cancelled",
        })),
    );
}

fn include_result(params: &Map<String, Value>) -> Result<bool, RpcError> {
    match params.get("include_result") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("include_result"),
            None,
        )),
    }
}

fn receipt_for_request(params: &Map<String, Value>) -> Result<(String, String), RpcError> {
    let session_id = required_string(params, "session_id")?;
    let admission_id = required_string(params, "admission_id")?;
    Ok((session_id, admission_id))
}

pub(crate) async fn handle(
    server: &RpcServer,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let root = server.inner.profile_root.clone();
    let instance = server.inner.instance_id.clone();
    let epoch = server.inner.authority_epoch as i64;
    match method {
        "prompt.receipt" => {
            let (session_id, admission_id) = receipt_for_request(params)?;
            let include = include_result(params)?;
            let row = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| refusal("not_found"))?;
            Ok(receipt_value(&row, epoch, include))
        }
        "prompt.cancel" => {
            let (session_id, admission_id) = receipt_for_request(params)?;
            let row = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| refusal("not_found"))?;
            if row.status == "unknown" {
                return Err(refusal("unknown_execution"));
            }
            if row.outcome.as_deref() == Some("steering") {
                return Err(refusal("stale_generation"));
            }
            if row.status == "terminal" {
                return Ok(receipt_value(&row, epoch, false));
            }
            if row.status == "queued" {
                if let Some(session) = server.live_session(&session_id) {
                    let mut state = lock(&session.state);
                    state
                        .queued
                        .retain(|queued| queued.admission_id != admission_id);
                }
                let updated = tokio::task::spawn_blocking({
                    let root = root.clone();
                    let admission_id = admission_id.clone();
                    move || cancel_queued(&root, &admission_id)
                })
                .await
                .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??;
                let updated = updated.ok_or_else(|| refusal("not_found"))?;
                if updated.outcome.as_deref() == Some("cancelled") {
                    emit_cancelled_completion(server, &session_id, &admission_id);
                }
                return Ok(receipt_value(&updated, epoch, false));
            }
            // Started admission: stop the live turn in the same call, then settle interrupted.
            let generation = row.generation;
            if let Some(session) = server.live_session(&session_id) {
                let cancel = {
                    let state = lock(&session.state);
                    if state.current_admission_id.as_deref() == Some(admission_id.as_str()) {
                        state.cancel.clone()
                    } else {
                        None
                    }
                };
                if let Some(cancel) = cancel {
                    cancel.cancel();
                }
            }
            tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let session_id = session_id.clone();
                move || {
                    let _ = settle(&root, &admission_id, "interrupted", None, None)?;
                    if let Some(generation) = generation {
                        let _ = settle_steers(&root, &session_id, generation, false)?;
                    }
                    Ok::<(), RpcError>(())
                }
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??;
            let updated = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .ok_or_else(|| refusal("not_found"))?;
            Ok(receipt_value(&updated, epoch, false))
        }
        "prompt.resolve_unknown" => {
            let (session_id, admission_id) = receipt_for_request(params)?;
            let generation = match params.get("execution_generation") {
                Some(Value::Number(number)) => number.as_i64().ok_or_else(|| {
                    refusal_detail(
                        "invalid_params",
                        "invalid_params",
                        Some("execution_generation"),
                        None,
                    )
                })?,
                _ => {
                    return Err(refusal_detail(
                        "invalid_params",
                        "invalid_params",
                        Some("execution_generation"),
                        None,
                    ));
                }
            };
            let row = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| refusal("not_found"))?;
            if row.generation == Some(generation)
                && row.status == "terminal"
                && (row.outcome.as_deref() == Some("interrupted") || row.result_json.is_some())
            {
                return Ok(receipt_value(&row, epoch, false));
            }
            if row.status != "unknown" || row.generation != Some(generation) {
                return Err(refusal("stale_generation"));
            }
            tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                move || settle(&root, &admission_id, "interrupted", None, None)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??;
            let updated = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .ok_or_else(|| refusal("not_found"))?;
            Ok(receipt_value(&updated, epoch, false))
        }
        "prompt.steer_queued" => {
            let _ = server.profile_root_for_params(params)?;
            let session_id = required_string(params, "session_id")?;
            let admission_id = required_string(params, "admission_id")?;
            let row = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| refusal("not_found"))?;
            if row.status == "terminal"
                && matches!(row.outcome.as_deref(), Some("steering" | "steered"))
            {
                return Ok(receipt_value(&row, epoch, false));
            }
            if row.status != "queued" {
                return Err(refusal("admission_started"));
            }
            let Some(session) = server.live_session(&session_id) else {
                return Err(refusal("session_idle"));
            };
            let (generation, steer) = {
                let state = lock(&session.state);
                if !state.running {
                    return Err(refusal("session_idle"));
                }
                let Some(generation) = state.current_generation else {
                    return Err(refusal("session_idle"));
                };
                let Some(steer) = state.steer.clone() else {
                    return Err(refusal("session_idle"));
                };
                (generation, steer)
            };
            let text = text_from_payload(&row);
            if text.trim().is_empty() {
                return Err(refusal_detail(
                    "steer_unavailable",
                    "steer_unavailable",
                    Some("admission_id"),
                    Some("the queued prompt has no text to steer"),
                ));
            }
            let root_for_db = root.clone();
            let admission_for_db = admission_id.clone();
            let instance_for_db = instance.clone();
            let steered = tokio::task::spawn_blocking(move || {
                steer_prompt_admission(
                    &root_for_db,
                    &admission_for_db,
                    generation,
                    epoch,
                    &instance_for_db,
                )
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))?;
            let (updated, fresh) = match steered {
                Ok(value) => value,
                Err(PromptAdmissionError::SessionIdle) => return Err(refusal("session_idle")),
                Err(error) => return Err(map_admission_error(error)),
            };
            if fresh {
                {
                    let mut state = lock(&session.state);
                    state
                        .queued
                        .retain(|queued| queued.admission_id != admission_id);
                }
                if !steer.push(&text) {
                    return Err(refusal_detail(
                        "steer_unavailable",
                        "steer_unavailable",
                        Some("admission_id"),
                        None,
                    ));
                }
            }
            Ok(receipt_value(&updated, epoch, false))
        }
        "prompt.replace_queued" => {
            let _ = server.profile_root_for_params(params)?;
            let session_id = required_string(params, "session_id")?;
            let admission_id = required_string(params, "admission_id")?;
            let submission_id = required_string(params, "submission_id")?;
            let text = match params.get("text") {
                Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
                _ => {
                    return Err(refusal_detail(
                        "invalid_params",
                        "invalid_params",
                        Some("text"),
                        None,
                    ));
                }
            };
            if let Some(display_kind) = params.get("display_kind")
                && !display_kind.is_null()
                && display_kind.as_str() != Some("hidden")
            {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("display_kind"),
                    None,
                ));
            }
            let old = tokio::task::spawn_blocking({
                let root = root.clone();
                let admission_id = admission_id.clone();
                let instance = instance.clone();
                move || normalized_row(&root, &admission_id, &instance)
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))??
            .filter(|row| row.session_id == session_id)
            .ok_or_else(|| refusal("not_found"))?;
            let new_id = replacement_id(&admission_id, &submission_id);
            let root_for_db = root.clone();
            let session_for_db = session_id.clone();
            let profile_for_db = profile_name(&root);
            let submission_for_db = submission_id.clone();
            let text_for_db = text.clone();
            let old_for_db = admission_id.clone();
            let new_for_db = new_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                admit_prompt(
                    &root_for_db,
                    NewPromptAdmission {
                        admission_id: &new_for_db,
                        request_id: &submission_for_db,
                        session_id: &session_for_db,
                        profile_name: &profile_for_db,
                        payload: &payload_for_text(&text_for_db),
                        status: "queued",
                        outcome: None,
                        owner_epoch: epoch,
                        owner_instance: None,
                        generation: None,
                        replaces_admission_id: Some(&old_for_db),
                    },
                )
            })
            .await
            .map_err(|error| RpcError::new(E_ADMISSIONS, error.to_string()))?;
            let (row, created) = match result {
                Ok(value) => value,
                Err(error) => return Err(map_admission_error(error)),
            };
            if created {
                if let Some(session) = server.live_session(&session_id) {
                    let mut state = lock(&session.state);
                    let mut peer_id = None;
                    if let Some(index) = state
                        .queued
                        .iter()
                        .position(|queued| queued.admission_id == admission_id)
                    {
                        if let Some(old) = state.queued.remove(index) {
                            peer_id = old.peer_id;
                        }
                    }
                    state.queued.push_back(crate::server::QueuedPrompt {
                        text,
                        peer_id,
                        admission_id: row.admission_id.clone(),
                    });
                }
                if old.status == "queued" {
                    emit_cancelled_completion(server, &session_id, &admission_id);
                }
            }
            Ok(receipt_value(&row, epoch, false))
        }
        _ => Err(refusal("not_found")),
    }
}
