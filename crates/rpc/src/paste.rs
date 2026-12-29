//! `paste.collapse`: spill a large composer paste to `<profile>/pastes/` and return
//! the inline placeholder, mirroring upstream `tui_gateway/methods_complete.py`.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Local;
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const EMPTY_PASTE: i32 = 4004;
const PASTE_FAILED: i32 = 5000;

pub(crate) fn collapse(
    profile_root: &Path,
    counter: &AtomicU64,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let text = params
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| RpcError::new(EMPTY_PASTE, "empty paste"))?;
    let line_count = text.matches('\n').count() + 1;
    let paste_dir = profile_root.join("pastes");
    fs::create_dir_all(&paste_dir)
        .map_err(|error| RpcError::new(PASTE_FAILED, format!("failed to save paste: {error}")))?;
    let sequence = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let stamp = Local::now().format("%H%M%S");
    let path = paste_dir.join(format!("paste_{sequence}_{stamp}.txt"));
    fs::write(&path, text)
        .map_err(|error| RpcError::new(PASTE_FAILED, format!("failed to save paste: {error}")))?;
    let path_string = path.to_string_lossy().into_owned();
    let placeholder =
        format!("[Pasted text #{sequence}: {line_count} lines \u{2192} {path_string}]");
    Ok(json!({
        "placeholder": placeholder,
        "path": path_string,
        "lines": line_count,
    }))
}
