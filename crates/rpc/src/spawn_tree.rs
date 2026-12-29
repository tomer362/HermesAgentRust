//! Spawn-tree snapshot RPCs (`spawn_tree.save` / `spawn_tree.list` / `spawn_tree.load`).
//!
//! Layout mirrors upstream `tui_gateway/server.py`: `<profile>/spawn-trees/<sanitized
//! session id>/<UTC timestamp>.json` plus a per-session `_index.jsonl` cache. Snapshot files
//! are real paths the TUI owns; `spawn_tree.load` stays confined to the spawn-trees root.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

const SPAWN_TREE_INDEX: &str = "_index.jsonl";
const MAX_SNAPSHOT_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn spawn_trees_root(profile_root: &Path) -> Result<PathBuf, RpcError> {
    let root = profile_root.join("spawn-trees");
    fs::create_dir_all(&root)
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.save failed: {error}")))?;
    Ok(root)
}

fn sanitize_session_dir(session_id: &str) -> String {
    let sanitized: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unknown".to_owned()
    } else {
        sanitized
    }
}

fn session_dir(profile_root: &Path, session_id: &str) -> Result<PathBuf, RpcError> {
    let root = spawn_trees_root(profile_root)?;
    let dir = root.join(sanitize_session_dir(session_id));
    fs::create_dir_all(&dir)
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.save failed: {error}")))?;
    Ok(dir)
}

fn append_index(dir: &Path, entry: &Value) {
    let path = dir.join(SPAWN_TREE_INDEX);
    let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let line = format!("{entry}\n");
    let _ = file.write_all(line.as_bytes());
}

fn read_index(dir: &Path) -> Vec<Value> {
    let path = dir.join(SPAWN_TREE_INDEX);
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}'))
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn legacy_entry(path: &Path, dir_name: &str) -> Option<Value> {
    let metadata = fs::metadata(path).ok()?;
    let raw: Map<String, Value> = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let count = raw
        .get("subagents")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let finished = raw
        .get("finished_at")
        .and_then(Value::as_f64)
        .or_else(|| {
            metadata.modified().ok().map(|time| {
                time.duration_since(UNIX_EPOCH)
                    .map_or(0.0, |elapsed| elapsed.as_secs_f64())
            })
        })
        .unwrap_or(0.0);
    let session_id = raw
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(dir_name);
    Some(json!({
        "path": path.to_string_lossy(),
        "session_id": session_id,
        "started_at": raw.get("started_at").cloned().unwrap_or(Value::Null),
        "finished_at": finished,
        "label": raw.get("label").and_then(Value::as_str).unwrap_or(""),
        "count": count,
    }))
}

fn entry_exists(entry: &Value) -> bool {
    entry
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| Path::new(path).exists())
}

pub(crate) fn save(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let subagents = params
        .get("subagents")
        .and_then(Value::as_array)
        .filter(|subagents| !subagents.is_empty())
        .cloned()
        .ok_or_else(|| RpcError::new(4000, "subagents list required"))?;
    let session_id = param_string(params, "session_id");
    let dir_key = if session_id.is_empty() {
        "default"
    } else {
        session_id.as_str()
    };
    let dir = session_dir(profile_root, dir_key)?;
    let finished_at = params
        .get("finished_at")
        .and_then(Value::as_f64)
        .unwrap_or_else(now_secs);
    let started_at = params.get("started_at").and_then(Value::as_f64);
    let label = params
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let seconds = finished_at.trunc() as i64;
    let stamp = DateTime::<Utc>::from_timestamp(seconds, 0)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).expect("epoch is valid"))
        .format("%Y%m%dT%H%M%S")
        .to_string();
    let path = dir.join(format!("{stamp}.json"));
    let meta = json!({
        "session_id": session_id,
        "started_at": started_at,
        "finished_at": finished_at,
        "label": label,
    });
    let mut document = Map::new();
    document.insert("session_id".to_owned(), json!(session_id));
    document.insert("started_at".to_owned(), json!(started_at));
    document.insert("finished_at".to_owned(), json!(finished_at));
    document.insert("label".to_owned(), json!(label));
    document.insert("subagents".to_owned(), Value::Array(subagents.clone()));
    let text = serde_json::to_string(&Value::Object(document))
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.save failed: {error}")))?;
    fs::write(&path, text)
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.save failed: {error}")))?;
    append_index(
        &dir,
        &json!({
            "path": path.to_string_lossy(),
            "session_id": meta["session_id"],
            "started_at": meta["started_at"],
            "finished_at": meta["finished_at"],
            "label": meta["label"],
            "count": subagents.len(),
        }),
    );
    Ok(json!({
        "path": path.to_string_lossy(),
        "session_id": session_id,
    }))
}

pub(crate) fn list(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let cross_session = params
        .get("cross_session")
        .is_some_and(|value| match value {
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_i64().is_some_and(|value| value != 0),
            Value::String(text) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            Value::Array(values) => !values.is_empty(),
            Value::Object(values) => !values.is_empty(),
            Value::Null => false,
        });
    let root = spawn_trees_root(profile_root)?;
    let dirs: Vec<PathBuf> = if cross_session {
        let mut dirs: Vec<PathBuf> = fs::read_dir(&root)
            .map_err(|error| RpcError::new(5000, format!("spawn_tree.list failed: {error}")))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        dirs
    } else {
        vec![session_dir(
            profile_root,
            if session_id.is_empty() {
                "default"
            } else {
                session_id.as_str()
            },
        )?]
    };
    let mut entries = Vec::new();
    for dir in dirs {
        let indexed = read_index(&dir);
        if !indexed.is_empty() {
            entries.extend(indexed.into_iter().filter(entry_exists));
            continue;
        }
        let dir_name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unknown")
            .to_owned();
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.file_name().and_then(|name| name.to_str()) == Some(SPAWN_TREE_INDEX)
                || path.extension().and_then(|ext| ext.to_str()) != Some("json")
            {
                continue;
            }
            if let Some(row) = legacy_entry(&path, &dir_name) {
                entries.push(row);
            }
        }
    }
    entries.sort_by(|left, right| {
        let l = left
            .get("finished_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let r = right
            .get("finished_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        r.partial_cmp(&l).unwrap_or(std::cmp::Ordering::Equal)
    });
    let limit = params
        .get("limit")
        .and_then(|value| match value {
            Value::Number(number) => number
                .as_u64()
                .or_else(|| number.as_i64().map(|value| value.max(0) as u64)),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            _ => None,
        })
        .filter(|limit| *limit > 0)
        .unwrap_or(50) as usize;
    entries.truncate(limit);
    Ok(json!({ "entries": entries }))
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

pub(crate) fn load(profile_root: &Path, params: &Map<String, Value>) -> Result<Value, RpcError> {
    let raw_path = param_string(params, "path");
    if raw_path.is_empty() {
        return Err(RpcError::new(4000, "path required"));
    }
    let root = spawn_trees_root(profile_root)?
        .canonicalize()
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.load failed: {error}")))?;
    let requested = PathBuf::from(&raw_path);
    let resolved = if requested.exists() {
        let canonical = requested
            .canonicalize()
            .map_err(|error| RpcError::new(5000, format!("spawn_tree.load failed: {error}")))?;
        if !canonical.starts_with(&root) {
            return Err(RpcError::new(
                4030,
                format!(
                    "path outside spawn-trees root: {} is not in {}",
                    canonical.display(),
                    root.display()
                ),
            ));
        }
        canonical
    } else {
        let lexical = lexical_absolute(&requested);
        if !lexical.starts_with(&root) {
            return Err(RpcError::new(
                4030,
                format!(
                    "path outside spawn-trees root: {} is not in {}",
                    lexical.display(),
                    root.display()
                ),
            ));
        }
        return Err(RpcError::new(
            5000,
            format!(
                "spawn_tree.load failed: No such file or directory: {}",
                lexical.display()
            ),
        ));
    };
    let metadata = fs::metadata(&resolved)
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.load failed: {error}")))?;
    if metadata.len() > MAX_SNAPSHOT_FILE_BYTES {
        return Err(RpcError::new(
            5000,
            "spawn_tree.load failed: snapshot exceeds the 32 MB limit",
        ));
    }
    let text = fs::read_to_string(&resolved)
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.load failed: {error}")))?;
    let payload: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| RpcError::new(5000, format!("spawn_tree.load failed: {error}")))?;
    if !payload.is_object() {
        return Err(RpcError::new(
            5000,
            "spawn_tree.load failed: snapshot is not a JSON object",
        ));
    }
    Ok(payload)
}
