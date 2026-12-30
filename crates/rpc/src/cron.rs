//! Cron RPCs: `cron.manage` (profile `cron/jobs.json` store via `hermes_tools::cronjob_manage`)
//! and the bounded canonical producer/observer methods `cron.submit`, `cron.status`,
//! `cron.cancel`, `cron.recover` backed by the durable `gateway_admissions` ledger and a small
//! request-identity projection in `state_meta`. Execution of admitted fires remains the
//! scheduler's responsibility (no in-process cron runner is attached here).

use std::path::Path;

use hermes_contracts::SessionId;
use hermes_sqlite::{AdmissionDecision, AdmissionStatus};
use hermes_tools::cronjob_manage::CronjobManage;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::RpcError;

const E_CRON_MANAGE: i32 = 5023;
const E_UNKNOWN_ACTION: i32 = 4016;
const E_REFUSAL: i32 = 4001;

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn refusal(reason: &str) -> RpcError {
    RpcError::new(E_REFUSAL, reason).with_data(json!({"reason": reason}))
}

fn parse_tool_response(raw: String) -> Result<Value, RpcError> {
    serde_json::from_str::<Value>(&raw).map_err(|error| {
        RpcError::new(
            E_CRON_MANAGE,
            format!("cron job response was not valid JSON: {error}"),
        )
    })
}

pub(crate) async fn manage(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "list".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    let manager = CronjobManage::new(profile_root);
    let name = param_string(params, "name");
    match action.as_str() {
        "list" => {
            let include_disabled = truthy(params.get("include_disabled"));
            let args = json!({"action": "list", "include_disabled": include_disabled});
            let mut result = parse_tool_response(manager.invoke(&args).await)?;
            let profile = param_string(params, "profile");
            if !profile.is_empty()
                && let Some(object) = result.as_object_mut()
            {
                object.insert("scoped".to_owned(), json!(profile));
            }
            Ok(result)
        }
        "add" => {
            let mut args = Map::new();
            args.insert("action".to_owned(), json!("create"));
            if !name.is_empty() {
                args.insert("name".to_owned(), json!(name));
            }
            if let Some(schedule) = params.get("schedule") {
                args.insert("schedule".to_owned(), schedule.clone());
            }
            if let Some(prompt) = params.get("prompt") {
                args.insert("prompt".to_owned(), prompt.clone());
            }
            if let Some(repeat) = params.get("repeat").filter(|value| !value.is_null()) {
                let parsed = repeat.as_u64().or_else(|| {
                    repeat
                        .as_str()
                        .map(str::trim)
                        .filter(|text| {
                            !text.is_empty() && text.chars().all(|ch| ch.is_ascii_digit())
                        })
                        .and_then(|text| text.parse::<u64>().ok())
                });
                if let Some(times) = parsed {
                    args.insert("repeat".to_owned(), json!(times));
                }
            }
            if params
                .get("continuity")
                .is_some_and(|value| !value.is_null())
            {
                args.insert(
                    "continuity".to_owned(),
                    json!(truthy(params.get("continuity"))),
                );
            }
            let deliver = param_string(params, "deliver");
            if !deliver.is_empty() {
                args.insert("deliver".to_owned(), json!(deliver));
            }
            parse_tool_response(manager.invoke(&Value::Object(args)).await)
        }
        "remove" | "pause" | "resume" => {
            let args = json!({"action": action, "job_id": name});
            parse_tool_response(manager.invoke(&args).await)
        }
        other => Err(RpcError::new(
            E_UNKNOWN_ACTION,
            format!("unknown cron action: {other}"),
        )),
    }
}

fn request_digest(job_id: &str, request_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(job_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(request_id.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn request_meta_key(job_id: &str, request_id: &str) -> String {
    format!("cron.request.{}", request_digest(job_id, request_id))
}

fn cron_session_id(profile_root: &Path, job_id: &str, request_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(profile_root.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(job_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(request_id.as_bytes());
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("cron_{}", &digest[..16])
}

fn parse_cron_params(
    params: &Map<String, Value>,
) -> Result<(String, String, Option<String>), RpcError> {
    let job_id = param_string(params, "job_id");
    let request_id = param_string(params, "request_id");
    if job_id.is_empty() || request_id.is_empty() || request_id.len() > 256 {
        return Err(refusal("invalid_params"));
    }
    if request_id.contains(':') {
        return Err(refusal("invalid_params"));
    }
    let extra_prompt = match params.get("extra_prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => return Err(refusal("invalid_params")),
    };
    Ok((job_id, request_id, extra_prompt))
}

fn admission_result(status: AdmissionStatus, outcome: Option<&str>) -> Value {
    match status {
        AdmissionStatus::Queued => json!({"status": "queued", "result": null, "job_flags": {}}),
        AdmissionStatus::Running => json!({"status": "started", "result": null, "job_flags": {}}),
        AdmissionStatus::Done | AdmissionStatus::Cancelled => json!({
            "status": "terminal",
            "result": [false, "", "", outcome.unwrap_or("unknown_execution")],
            "job_flags": {},
        }),
    }
}

pub(crate) async fn submit(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let (job_id, request_id, extra_prompt) = parse_cron_params(params)?;
    let job = hermes_tools::cronjob_manage::api_cron_get(profile_root, &job_id)
        .map_err(|error| RpcError::new(E_CRON_MANAGE, error))?;
    let Some(job) = job else {
        return Err(refusal("not_found"));
    };
    if job.get("no_agent").and_then(Value::as_bool) == Some(true) {
        return Err(refusal("not_found"));
    }
    if let Some(workdir) = job
        .get("workdir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|workdir| !workdir.is_empty())
        && !Path::new(workdir).is_dir()
    {
        return Err(refusal("invalid_workdir"));
    }
    let session_id = cron_session_id(profile_root, &job_id, &request_id);
    let parsed_id: SessionId = session_id.parse().map_err(|_| refusal("invalid_params"))?;
    let existing =
        hermes_sqlite::session_export_metadata(profile_root.to_path_buf(), parsed_id.clone())
            .await
            .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?;
    if existing.is_none() {
        let job_name = job.get("name").and_then(Value::as_str).map(str::to_owned);
        hermes_sqlite::seed_session(
            profile_root.to_path_buf(),
            hermes_sqlite::SeedSession {
                id: parsed_id,
                source: "cron".to_owned(),
                cwd: job
                    .get("workdir")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                title: job_name,
                model: None,
                provider: None,
                parent_session_id: None,
                system_prompt: None,
                messages: Vec::new(),
                origin_json: None,
                profile_name: None,
            },
        )
        .await
        .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?;
    }
    let message_id = format!("cron:{job_id}:{request_id}");
    let payload = json!({"text": extra_prompt.clone().unwrap_or_default()}).to_string();
    let seq = match hermes_sqlite::admit_gateway_admission(
        profile_root,
        &session_id,
        Some(&message_id),
        &payload,
    )
    .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?
    {
        AdmissionDecision::Admitted { admission, .. } => admission.seq,
        AdmissionDecision::Conflict { .. } => return Err(refusal("admission_conflict")),
        AdmissionDecision::QueueFull => return Err(refusal("queue_full")),
    };
    let admission_id = seq.to_string();
    let meta = json!({
        "seq": seq,
        "extra_prompt": extra_prompt,
        "session_id": session_id,
        "admission_id": admission_id,
        "job_id": job_id,
        "request_id": request_id,
    });
    hermes_sqlite::state_meta_set_sync(
        profile_root,
        &request_meta_key(&job_id, &request_id),
        &meta.to_string(),
    )
    .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?;
    Ok(json!({
        "session_id": session_id,
        "admission_id": admission_id,
    }))
}

fn parse_meta(raw: Option<String>) -> Option<Value> {
    let raw = raw?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn admission_for(
    profile_root: &Path,
    session_id: &str,
    admission_id: &str,
) -> Result<hermes_sqlite::GatewayAdmission, RpcError> {
    let seq = admission_id
        .trim()
        .parse::<i64>()
        .map_err(|_| refusal("permission_denied"))?;
    let row = hermes_sqlite::gateway_admission_by_seq(profile_root, seq)
        .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?
        .ok_or_else(|| refusal("permission_denied"))?;
    if row.session_key != session_id {
        return Err(refusal("permission_denied"));
    }
    Ok(row)
}

pub(crate) fn status(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let admission_id = param_string(params, "admission_id");
    if session_id.is_empty() || admission_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let row = admission_for(profile_root, &session_id, &admission_id)?;
    Ok(admission_result(row.status, row.outcome.as_deref()))
}

pub(crate) fn cancel(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let admission_id = param_string(params, "admission_id");
    if session_id.is_empty() || admission_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let row = admission_for(profile_root, &session_id, &admission_id)?;
    if row.status.is_active() {
        hermes_sqlite::settle_gateway_admission(
            profile_root,
            row.seq,
            AdmissionStatus::Cancelled,
            Some("cancelled"),
        )
        .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?;
    }
    Ok(json!({"ok": true}))
}

pub(crate) fn recover(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let (job_id, request_id, extra_prompt) = parse_cron_params(params)?;
    let key = request_meta_key(&job_id, &request_id);
    let Some(meta) = hermes_sqlite::state_meta_get_sync(profile_root, &key)
        .map_err(|error| RpcError::new(E_CRON_MANAGE, error.to_string()))?
        .and_then(|raw| parse_meta(Some(raw)))
    else {
        return Ok(json!({"status": "missing", "result": null}));
    };
    let stored_extra = match meta.get("extra_prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    };
    if stored_extra != extra_prompt {
        return Err(refusal("admission_conflict"));
    }
    let Some(session_id) = meta.get("session_id").and_then(Value::as_str) else {
        return Ok(json!({"status": "missing", "result": null}));
    };
    let Some(admission_id) = meta.get("admission_id").and_then(Value::as_str) else {
        return Ok(json!({"status": "missing", "result": null}));
    };
    let row = admission_for(profile_root, session_id, admission_id)?;
    let mut state = admission_result(row.status, row.outcome.as_deref());
    if let Some(object) = state.as_object_mut() {
        object.insert("session_id".to_owned(), json!(session_id));
        object.insert("admission_id".to_owned(), json!(admission_id));
        if let Ok(Some(job)) = hermes_tools::cronjob_manage::api_cron_get(profile_root, &job_id) {
            object.insert("job".to_owned(), job);
        }
    }
    Ok(state)
}
