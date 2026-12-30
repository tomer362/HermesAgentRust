//! `worker.register`, `worker.adopt` and `worker.persist`: bounded managed-worker execution
//! methods over the durable `hermes_sqlite` worker ledger with an injectable process-liveness
//! proof seam.
//!
//! The legacy RPC transport has a single local trust domain (no per-connection worker tickets),
//! so the capability gate is the local connection itself; the producer claim is still bound to
//! profile/session/execution/generation/pid/birth/secret and checked against the live process
//! through [`WorkerProcessProbe`]. The default probe verifies same-host process liveness and a
//! start-time fingerprint from `hermes_config::gateway_pid`; hosts/tests can inject their own
//! proof. `worker.persist` supports a bounded operation subset (see
//! `crates/sqlite/src/worker_executions.rs`); unsupported operations fail closed.

use std::path::Path;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::protocol::{RpcError, refusal, refusal_detail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerProbeRefusal {
    NotLive,
    PermissionDenied,
}

pub trait WorkerProcessProbe: Send + Sync {
    fn probe(&self, pid: u32, birth: f64) -> Result<(), WorkerProbeRefusal>;
}

pub struct LocalWorkerProcessProbe;

impl WorkerProcessProbe for LocalWorkerProcessProbe {
    fn probe(&self, pid: u32, birth: f64) -> Result<(), WorkerProbeRefusal> {
        if pid == 0 || pid == std::process::id() {
            return Err(WorkerProbeRefusal::PermissionDenied);
        }
        if !hermes_config::gateway_pid::is_alive(pid) {
            return Err(WorkerProbeRefusal::NotLive);
        }
        let Some(fingerprint) = hermes_config::gateway_pid::process_start_time(pid) else {
            return Err(WorkerProbeRefusal::NotLive);
        };
        let fingerprint = fingerprint as f64;
        let matches = (birth - fingerprint).abs() <= 0.5
            || (birth * 100.0 - fingerprint).abs() <= 200.0
            || (birth - fingerprint / 100.0).abs() <= 2.0;
        if !matches {
            return Err(WorkerProbeRefusal::PermissionDenied);
        }
        Ok(())
    }
}

const E_WORKER_STORE: i32 = 5007;

fn string_field(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn integer_field(params: &Map<String, Value>, key: &str) -> Option<i64> {
    params.get(key).and_then(|value| match value {
        Value::Number(number) if !value.is_boolean() => number.as_i64(),
        _ => None,
    })
}

fn number_field(params: &Map<String, Value>, key: &str) -> Option<f64> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn profile_matches(profile_root: &Path, requested: &str) -> bool {
    let requested = requested.trim();
    if requested.is_empty() {
        return false;
    }
    if requested == "default" || requested == profile_root.to_string_lossy() {
        return true;
    }
    if profile_root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == requested)
    {
        return true;
    }
    std::fs::canonicalize(profile_root)
        .ok()
        .is_some_and(|canonical| canonical.to_string_lossy() == requested)
}

struct Scope {
    profile_id: String,
    session_id: String,
    execution_id: String,
    generation: i64,
    pid: u32,
    birth: f64,
    secret: String,
}

fn parse_scope(profile_root: &Path, params: &Map<String, Value>) -> Result<Scope, RpcError> {
    let Some(profile_id) = string_field(params, "profile_id") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("profile_id"),
            None,
        ));
    };
    if !profile_matches(profile_root, &profile_id) {
        return Err(refusal("profile_mismatch"));
    }
    let Some(session_id) = string_field(params, "session_id").filter(|value| !value.is_empty())
    else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("session_id"),
            None,
        ));
    };
    let Some(execution_id) = string_field(params, "execution_id")
        .filter(|value| !value.is_empty() && value.len() <= 512)
    else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("execution_id"),
            None,
        ));
    };
    let Some(generation) = integer_field(params, "generation") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("generation"),
            None,
        ));
    };
    let Some(pid) = integer_field(params, "pid").and_then(|pid| u32::try_from(pid).ok()) else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("pid"),
            None,
        ));
    };
    if pid == 0 || pid == std::process::id() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("pid"),
            None,
        ));
    }
    let Some(birth) = number_field(params, "birth") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("birth"),
            None,
        ));
    };
    let Some(secret) = string_field(params, "secret") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("secret"),
            None,
        ));
    };
    if !(16..=256).contains(&secret.len()) {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("secret"),
            None,
        ));
    }
    Ok(Scope {
        profile_id,
        session_id,
        execution_id,
        generation,
        pid,
        birth,
        secret,
    })
}

fn claim(profile_root: &Path, scope: &Scope) -> String {
    let canonical = format!(
        "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
        profile_root.to_string_lossy(),
        scope.profile_id,
        scope.session_id,
        scope.execution_id,
        scope.generation,
        scope.pid,
        scope.birth.to_bits(),
        scope.secret
    );
    Sha256::digest(canonical.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn probe_worker(probe: &dyn WorkerProcessProbe, scope: &Scope) -> Result<(), RpcError> {
    probe
        .probe(scope.pid, scope.birth)
        .map_err(|refusal_reason| match refusal_reason {
            WorkerProbeRefusal::NotLive => refusal("worker_not_live"),
            WorkerProbeRefusal::PermissionDenied => refusal("permission_denied"),
        })
}

fn map_worker_error(error: hermes_sqlite::WorkerError) -> RpcError {
    match error {
        hermes_sqlite::WorkerError::NotFound => refusal("not_found"),
        hermes_sqlite::WorkerError::PermissionDenied => refusal("permission_denied"),
        hermes_sqlite::WorkerError::StaleGeneration => refusal("stale_generation"),
        hermes_sqlite::WorkerError::StaleEpoch => refusal("stale_epoch"),
        hermes_sqlite::WorkerError::AdmissionConflict => refusal("admission_conflict"),
        hermes_sqlite::WorkerError::InvalidParams => refusal("invalid_params"),
        hermes_sqlite::WorkerError::UnknownExecution => refusal("unknown_execution"),
        hermes_sqlite::WorkerError::UnsupportedProducer => refusal("unsupported_producer"),
        hermes_sqlite::WorkerError::Store(message) => RpcError::new(E_WORKER_STORE, message),
    }
}

fn execution_value(row: &hermes_sqlite::WorkerExecutionRow) -> Value {
    json!({
        "execution_id": row.execution_id,
        "session_id": row.session_id,
        "kind": row.kind,
        "owner_epoch": row.owner_epoch,
        "generation": row.generation,
        "status": row.status,
        "last_sequence": row.last_sequence,
    })
}

pub(crate) async fn handle(
    profile_root: &Path,
    epoch: i64,
    probe: &dyn WorkerProcessProbe,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let scope = parse_scope(profile_root, params)?;
    match method {
        "worker.register" => {
            let kind = string_field(params, "kind").unwrap_or_default();
            if kind != "compute" {
                return Err(refusal("unsupported_producer"));
            }
            probe_worker(probe, &scope)?;
            let claim = claim(profile_root, &scope);
            let root = profile_root.to_path_buf();
            let row = tokio::task::spawn_blocking(move || {
                hermes_sqlite::register_worker_execution(
                    &root,
                    epoch,
                    &scope.execution_id,
                    &scope.session_id,
                    scope.generation,
                    "compute",
                    &claim,
                    true,
                )
            })
            .await
            .map_err(|error| RpcError::new(E_WORKER_STORE, error.to_string()))?
            .map_err(map_worker_error)?;
            Ok(execution_value(&row))
        }
        "worker.adopt" => {
            probe_worker(probe, &scope)?;
            let claim = claim(profile_root, &scope);
            let root = profile_root.to_path_buf();
            let row = tokio::task::spawn_blocking(move || {
                hermes_sqlite::adopt_worker_execution(
                    &root,
                    epoch,
                    &scope.execution_id,
                    &scope.session_id,
                    scope.generation,
                    &claim,
                )
            })
            .await
            .map_err(|error| RpcError::new(E_WORKER_STORE, error.to_string()))?
            .map_err(map_worker_error)?;
            Ok(execution_value(&row))
        }
        "worker.persist" => {
            let Some(operation_epoch) = integer_field(params, "epoch") else {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("epoch"),
                    None,
                ));
            };
            let Some(sequence) = integer_field(params, "sequence") else {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("sequence"),
                    None,
                ));
            };
            let Some(operation) =
                string_field(params, "operation").filter(|value| !value.is_empty())
            else {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("operation"),
                    None,
                ));
            };
            let Some(payload) = params
                .get("payload")
                .filter(|value| value.is_object())
                .cloned()
            else {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("payload"),
                    None,
                ));
            };
            probe_worker(probe, &scope)?;
            let claim = claim(profile_root, &scope);
            let root = profile_root.to_path_buf();
            tokio::task::spawn_blocking(move || {
                hermes_sqlite::verify_worker_claim(
                    &root,
                    &scope.execution_id,
                    &scope.session_id,
                    scope.generation,
                    &claim,
                )?;
                hermes_sqlite::persist_worker_operation(
                    &root,
                    operation_epoch,
                    &scope.execution_id,
                    &scope.session_id,
                    scope.generation,
                    sequence,
                    &operation,
                    &payload,
                )
            })
            .await
            .map_err(|error| RpcError::new(E_WORKER_STORE, error.to_string()))?
            .map_err(map_worker_error)
        }
        _ => Err(refusal("not_found")),
    }
}
