//! `insights.get`: session/message counts over the last `days` from the profile store.

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_INSIGHTS: i32 = 5017;

pub(crate) async fn get(
    profile_root: &Path,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let days = match params.get("days") {
        None | Some(Value::Null) => 30i64,
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .ok_or_else(|| RpcError::invalid_params("days must be an integer"))?,
        Some(_) => return Err(RpcError::invalid_params("days must be an integer")),
    };
    if !(0..=3650).contains(&days) {
        return Err(RpcError::invalid_params("days must be between 0 and 3650"));
    }
    let root = profile_root.to_path_buf();
    let report = tokio::task::spawn_blocking(move || {
        hermes_sqlite::insights_report(&root, days as u32, None)
    })
    .await
    .map_err(|error| RpcError::new(E_INSIGHTS, error.to_string()))?
    .map_err(|error| RpcError::new(E_INSIGHTS, error.to_string()))?;
    let empty = report.empty;
    let sessions = if empty {
        0
    } else {
        report.overview.total_sessions
    };
    let messages = if empty {
        0
    } else {
        report.overview.total_messages
    };
    Ok(json!({
        "days": days,
        "sessions": sessions,
        "messages": messages,
    }))
}
