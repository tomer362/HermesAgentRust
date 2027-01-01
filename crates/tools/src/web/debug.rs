//! Per-call web tool debug session logging, after `tools/debug_helpers.py`.
//!
//! `WEB_TOOLS_DEBUG=true` records each `web_search` / `web_extract` call to
//! `<profile>/logs/web_tools_debug_<session>.json`. Disabled by default (a cheap no-op).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

pub(super) const TOOL_NAME: &str = "web_tools";

/// Process-wide `WEB_TOOLS_DEBUG` snapshot. Upstream's `DebugSession` is constructed at module
/// import and keeps that enabled flag for the process; reading the env per call would let a
/// mid-process env change start/stop logging. The lock is initialized on first use.
static ENV_ENABLED: OnceLock<bool> = OnceLock::new();

/// Resolve `slot` exactly once with `read` (injectable clock/env seam for tests).
pub(super) fn snapshot_enabled(slot: &OnceLock<bool>, read: impl FnOnce() -> bool) -> bool {
    *slot.get_or_init(read)
}

/// Whether `WEB_TOOLS_DEBUG=true` was set when the web tools first checked.
pub(super) fn env_debug_enabled() -> bool {
    snapshot_enabled(&ENV_ENABLED, || {
        std::env::var("WEB_TOOLS_DEBUG")
            .is_ok_and(|value| value.trim().eq_ignore_ascii_case("true"))
    })
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub(super) struct DebugSession {
    tool_name: &'static str,
    session_id: String,
    log_dir: PathBuf,
    start_time: String,
    calls: Vec<Value>,
}

impl DebugSession {
    pub(super) fn new(tool_name: &'static str, log_dir: PathBuf, session_id: String) -> Self {
        Self {
            tool_name,
            session_id,
            log_dir,
            start_time: now_iso(),
            calls: Vec::new(),
        }
    }

    pub(super) fn log_path(&self) -> PathBuf {
        self.log_dir
            .join(format!("{}_debug_{}.json", self.tool_name, self.session_id))
    }

    /// Append one tool-call entry to the in-memory log.
    pub(super) fn log_call(&mut self, call_name: &str, call_data: Value) {
        let mut entry = Map::new();
        entry.insert("timestamp".to_owned(), json!(now_iso()));
        entry.insert("tool_name".to_owned(), json!(call_name));
        if let Value::Object(map) = call_data {
            for (key, value) in map {
                entry.insert(key, value);
            }
        }
        self.calls.push(Value::Object(entry));
    }

    /// Flush the in-memory log to `<log_dir>/<tool>_debug_<session_id>.json`.
    pub(super) fn save(&self) -> std::io::Result<()> {
        write_debug_log(
            &self.log_path(),
            &json!({
                "session_id": self.session_id,
                "start_time": self.start_time,
                "end_time": now_iso(),
                "debug_enabled": true,
                "total_calls": self.calls.len(),
                "tool_calls": self.calls,
            }),
        )
    }
}

fn write_debug_log(path: &Path, payload: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    serde_json::to_writer_pretty(&mut staged, payload)?;
    use std::io::Write;
    staged.write_all(b"\n")?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_records_calls_and_writes_the_upstream_manifest_shape() {
        let temporary = tempfile::tempdir().unwrap();
        let log_dir = temporary.path().join("logs");
        let mut session = DebugSession::new(TOOL_NAME, log_dir.clone(), "session-1".to_owned());
        assert_eq!(session.session_id, "session-1");
        session.log_call(
            "web_search_tool",
            json!({
                "parameters": {"query": "rust", "limit": 5},
                "error": null,
                "results_count": 1,
                "original_response_size": 0,
                "final_response_size": 42
            }),
        );
        session.save().unwrap();
        let path = log_dir.join("web_tools_debug_session-1.json");
        assert_eq!(session.log_path(), path);
        let stored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored["session_id"], "session-1");
        assert_eq!(stored["debug_enabled"], true);
        assert_eq!(stored["total_calls"], 1);
        assert_eq!(stored["tool_calls"][0]["tool_name"], "web_search_tool");
        assert_eq!(stored["tool_calls"][0]["parameters"]["query"], "rust");
        assert!(stored["tool_calls"][0]["timestamp"].as_str().is_some());
        assert!(stored["start_time"].as_str().is_some());
        assert!(stored["end_time"].as_str().is_some());
    }

    #[test]
    fn saving_an_empty_session_writes_zero_calls() {
        let temporary = tempfile::tempdir().unwrap();
        let log_dir = temporary.path().join("logs");
        let session = DebugSession::new(TOOL_NAME, log_dir.clone(), "empty".to_owned());
        session.save().unwrap();
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(log_dir.join("web_tools_debug_empty.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["total_calls"], 0);
        assert_eq!(stored["tool_calls"], json!([]));
    }

    #[test]
    fn env_enabled_is_snapshotted_once_not_read_per_call() {
        let slot = OnceLock::new();
        let calls = std::cell::Cell::new(0u32);
        let first = snapshot_enabled(&slot, || {
            calls.set(calls.get() + 1);
            false
        });
        assert!(!first);
        // A second lookup never invokes the reader again even though the underlying env changed.
        let second = snapshot_enabled(&slot, || -> bool { panic!("must not re-read the env") });
        assert!(!second);
        assert_eq!(calls.get(), 1);
        let enabled = OnceLock::new();
        assert!(snapshot_enabled(&enabled, || true));
        assert!(snapshot_enabled(&enabled, || -> bool {
            panic!("must keep the snapshotted true")
        }));
    }
}
