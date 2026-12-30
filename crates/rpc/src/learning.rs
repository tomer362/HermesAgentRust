//! `learning.frames`, `learning.detail`, `learning.delete` and `learning.edit`.
//!
//! Uses the shared `hermes_tools::learning` graph/mutation/timeline renderer (also backing the
//! dashboard `/api/learning/*` routes) over the launch profile's skills and memory files.

use std::path::Path;

use hermes_tools::learning::{self, LearningNodeError};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const E_LEARNING: i32 = 5000;

fn int_or_default(params: &Map<String, Value>, key: &str, default: i64) -> Result<i64, ()> {
    match params.get(key) {
        None => Ok(default),
        Some(Value::Null) => Ok(default),
        Some(Value::Bool(flag)) => Ok(if *flag { 1 } else { default }),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))
            .ok_or(()),
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .or_else(|_| text.trim().parse::<f64>().map(|value| value.trunc() as i64))
            .map_err(|_| ()),
        Some(_) => Err(()),
    }
}

fn string_arg(params: &Map<String, Value>, key: &str) -> String {
    match params.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn mutation_value(result: Result<Value, LearningNodeError>) -> Value {
    match result {
        Ok(value) => value,
        Err(error) => json!({"ok": false, "message": error.to_string()}),
    }
}

pub(crate) async fn handle(
    profile_root: &Path,
    method: &str,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let root = profile_root.to_path_buf();
    let method_owned = method.to_owned();
    let params = params.clone();
    tokio::task::spawn_blocking(move || match method_owned.as_str() {
        "learning.frames" => {
            let parsed = (|| -> Result<(i64, i64, i64), ()> {
                Ok((
                    int_or_default(&params, "cols", 80)?,
                    int_or_default(&params, "rows", 24)?,
                    int_or_default(&params, "frames", 48)?,
                ))
            })();
            let (cols, rows, frames) = match parsed {
                Ok(values) if values.0 != 0 && values.1 != 0 && values.2 != 0 => values,
                Ok((cols, rows, frames)) => (
                    if cols == 0 { 80 } else { cols },
                    if rows == 0 { 24 } else { rows },
                    if frames == 0 { 48 } else { frames },
                ),
                Err(()) => (80, 24, 48),
            };
            let graph = learning::build_graph(&root);
            let colors = usize::try_from(cols.max(20)).unwrap_or(80);
            let lines = usize::try_from(rows.max(10)).unwrap_or(24);
            let frames = usize::try_from(frames.max(2)).unwrap_or(48);
            Ok(learning::render_frames(&graph, colors, lines, frames))
        }
        "learning.detail" => {
            let id = string_arg(&params, "id");
            Ok(mutation_value(learning::node_detail(&root, &id)))
        }
        "learning.delete" => {
            let id = string_arg(&params, "id");
            Ok(mutation_value(learning::delete_node(&root, &id)))
        }
        "learning.edit" => {
            let id = string_arg(&params, "id");
            let content = string_arg(&params, "content");
            Ok(mutation_value(learning::edit_node(&root, &id, &content)))
        }
        other => Err(RpcError::new(
            E_LEARNING,
            format!("{other} failed: unsupported learning method"),
        )),
    })
    .await
    .map_err(|error| RpcError::new(E_LEARNING, format!("{method} failed: {error}")))?
}
