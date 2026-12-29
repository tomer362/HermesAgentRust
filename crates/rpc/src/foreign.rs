//! RPC browser for Claude Code / Codex CLI histories (`session.foreign.*`).
//!
//! The parser/discovery/import core lives in `hermes_sqlite::foreign_sessions`
//! so the CLI picker and this browser share one implementation.

use std::path::Path;

use hermes_sqlite::foreign_sessions::{
    ForeignError, ForeignRoots, import_foreign_browser_session, list_foreign_sessions,
    preview_foreign_session,
};
use serde_json::{Map, Value};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn foreign_error(error: ForeignError, io_message: &str) -> RpcError {
    match error {
        ForeignError::Invalid(message) => RpcError::new(INVALID_PARAMS, message),
        ForeignError::Io(_) => RpcError::new(-32000, io_message),
    }
}

fn integer_param(params: &Map<String, Value>, key: &str, default: i64) -> Result<i64, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "Invalid session page")),
        Some(_) => Err(RpcError::new(INVALID_PARAMS, "Invalid session page")),
    }
}

fn source_param(params: &Map<String, Value>) -> Result<Option<String>, RpcError> {
    match params.get("source") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(source)) => {
            let source = source.trim();
            if source.is_empty() {
                Ok(None)
            } else {
                Ok(Some(source.to_owned()))
            }
        }
        Some(_) => Err(RpcError::new(INVALID_PARAMS, "Unknown session source")),
    }
}

pub(crate) fn list(roots: &ForeignRoots, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let source = source_param(params)?;
    let offset = integer_param(params, "offset", 0)?;
    let limit = integer_param(params, "limit", 25)?;
    list_foreign_sessions(source.as_deref(), offset, limit, roots)
        .map_err(|error| foreign_error(error, "Could not read session folders on this backend"))
}

pub(crate) fn preview(
    profile_root: &Path,
    roots: &ForeignRoots,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let handle = params.get("id").and_then(Value::as_str);
    preview_foreign_session(profile_root, handle, roots)
        .map_err(|error| foreign_error(error, "Could not read this session on the backend"))
}

pub(crate) async fn import(
    profile_root: &Path,
    roots: &ForeignRoots,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let handle = params.get("id").and_then(Value::as_str);
    let profile = params
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|profile| !profile.is_empty());
    import_foreign_browser_session(profile_root, handle, roots, profile)
        .await
        .map_err(|error| foreign_error(error, "Could not read this session on the backend"))
}
