//! Workspace detection RPCs: `project.facts` and `verification.status`.
//!
//! Both read the bounded coding-context / verification-evidence helpers in `hermes-sqlite`;
//! neither runs checks or mutates workspace state.

use std::path::{Path, PathBuf};

use hermes_sqlite::verification_evidence::{
    project_facts_json, verification_status as sqlite_verification_status,
};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn default_cwd() -> String {
    std::env::var("TERMINAL_CWD")
        .ok()
        .map(|cwd| cwd.trim().to_owned())
        .filter(|cwd| !cwd.is_empty())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "/".to_owned())
}

pub(crate) fn project_facts(params: &Map<String, Value>) -> Result<Value, RpcError> {
    let cwd = {
        let explicit = param_string(params, "cwd");
        if explicit.is_empty() {
            default_cwd()
        } else {
            explicit
        }
    };
    let cwd_for_task = PathBuf::from(cwd);
    let facts = std::panic::catch_unwind(|| project_facts_json(&cwd_for_task)).unwrap_or(None);
    Ok(json!({ "facts": facts }))
}

pub(crate) fn verification_status(
    profile_root: &Path,
    session_id: &str,
    cwd: &Path,
) -> Result<Value, RpcError> {
    let session_id = session_id.trim();
    let status = sqlite_verification_status(profile_root, session_id, cwd);
    Ok(json!({ "verification": status.to_json() }))
}
