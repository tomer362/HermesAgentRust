//! `inbox.list` / `inbox.read`: the profile's cron Inbox over `cron_inbox` markers in the
//! session store (`hermes_sqlite::list_cron_inbox` / `mark_cron_inbox_read`).

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::protocol::{RpcError, refusal, refusal_detail};
use crate::server::now_secs;

const E_INBOX_STORE: i32 = 5007;

pub(crate) async fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "inbox.list" => {
            let limit = match params.get("limit") {
                None | Some(Value::Null) => 50i64,
                Some(Value::Number(number)) => match number.as_i64() {
                    Some(limit) if (1..=200).contains(&limit) => limit,
                    _ => return Err(invalid_limit()),
                },
                Some(_) => return Err(invalid_limit()),
            };
            let root = profile_root.to_path_buf();
            let (items, unread_count) = tokio::task::spawn_blocking(move || {
                hermes_sqlite::list_cron_inbox(&root, limit as usize)
            })
            .await
            .map_err(|error| RpcError::new(E_INBOX_STORE, error.to_string()))?
            .map_err(|error| RpcError::new(E_INBOX_STORE, error.to_string()))?;
            let items: Vec<Value> = items
                .into_iter()
                .map(|item| {
                    json!({
                        "session_id": item.session_id,
                        "job_id": item.job_id,
                        "job_name": item.job_name,
                        "delivered_at": item.delivered_at,
                        "preview": item.preview,
                        "unread": item.unread,
                        "running": item.running,
                    })
                })
                .collect();
            Ok(json!({"items": items, "unread_count": unread_count}))
        }
        "inbox.read" => {
            let Some(session_id) = params.get("session_id").and_then(Value::as_str) else {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("session_id"),
                    None,
                ));
            };
            let read = match params.get("read") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(read)) => *read,
                Some(_) => {
                    return Err(refusal_detail(
                        "invalid_params",
                        "invalid_params",
                        Some("read"),
                        None,
                    ));
                }
            };
            let root = profile_root.to_path_buf();
            let session_id_owned = session_id.to_owned();
            let found = tokio::task::spawn_blocking(move || {
                hermes_sqlite::mark_cron_inbox_read(&root, &session_id_owned, read, now_secs())
            })
            .await
            .map_err(|error| RpcError::new(E_INBOX_STORE, error.to_string()))?
            .map_err(|error| RpcError::new(E_INBOX_STORE, error.to_string()))?;
            if !found {
                return Err(refusal("not_found"));
            }
            Ok(json!({"session_id": session_id, "unread": !read}))
        }
        _ => Err(refusal("not_found")),
    }
}

fn invalid_limit() -> RpcError {
    refusal_detail(
        "invalid_params",
        "invalid_params",
        Some("limit"),
        Some("must be an integer 1..200"),
    )
}
