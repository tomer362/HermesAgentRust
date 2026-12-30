//! `message.react`: Tapback-style reactions on durable transcript rows
//! (`hermes_sqlite::set_message_reaction`).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::protocol::{RpcError, refusal_detail};

const E_ROW_OR_ROLE: i32 = 4023;
const E_EMOJI: i32 = 4024;
const E_AUTHOR: i32 = 4025;
const E_NO_MESSAGE: i32 = 4040;
const E_STORE: i32 = 5007;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

pub(crate) async fn react(
    profile_root: &Path,
    session_id: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let row_id = match params.get("row_id") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(number.as_i64().ok_or_else(|| {
            refusal_detail("invalid_params", "invalid_params", Some("row_id"), None)
        })?),
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("row_id"),
                None,
            ));
        }
    };
    let newest_role = params
        .get("newest_role")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if row_id.is_none() && !matches!(newest_role, "user" | "assistant") {
        return Err(RpcError::new(
            E_ROW_OR_ROLE,
            "row_id or newest_role required",
        ));
    }
    let emoji = match params.get("emoji") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(RpcError::new(
                    E_EMOJI,
                    "emoji must be a non-empty string or null",
                ));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => {
            return Err(RpcError::new(
                E_EMOJI,
                "emoji must be a non-empty string or null",
            ));
        }
    };
    let author = params
        .get("author")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|author| !author.is_empty())
        .unwrap_or("user");
    if !matches!(author, "user" | "agent") {
        return Err(RpcError::new(E_AUTHOR, "author must be 'user' or 'agent'"));
    }
    let row_id = match row_id {
        Some(row_id) => row_id,
        None => hermes_sqlite::latest_message_row_id(profile_root, session_id, newest_role, 0)
            .map_err(|error| RpcError::new(E_STORE, error))?
            .ok_or_else(|| RpcError::new(E_NO_MESSAGE, "no message to react to yet"))?,
    };
    let reactions = hermes_sqlite::set_message_reaction(
        profile_root,
        session_id,
        row_id,
        emoji.as_deref(),
        author,
        now_secs(),
    )
    .map_err(|error| RpcError::new(E_STORE, error))?;
    let Some(reactions) = reactions else {
        return Err(RpcError::new(
            E_NO_MESSAGE,
            "message not found in this session",
        ));
    };
    let reactions: Vec<Value> = reactions
        .into_iter()
        .map(|reaction| {
            let mut row = Map::new();
            row.insert("emoji".to_owned(), json!(reaction.emoji));
            row.insert("author".to_owned(), json!(reaction.author));
            row.insert("at".to_owned(), json!(reaction.at));
            if reaction.seen {
                row.insert("seen".to_owned(), json!(true));
            }
            Value::Object(row)
        })
        .collect();
    Ok(json!({"row_id": row_id, "reactions": reactions}))
}
