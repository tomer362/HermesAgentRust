//! Structured dashboard-auth audit log (`<profile>/logs/dashboard-auth.log`).
//!
//! Bounded port of upstream `hermes_cli/dashboard_auth/audit.py`: one JSON object per line,
//! token-like fields dropped before serialisation, long values truncated, and size-based
//! rotation (5 MiB, three backups). Write failures never fail authentication.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Map, Value, json};

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const BACKUP_COUNT: usize = 3;
const MAX_FIELD_LENGTH: usize = 256;
const TRUNCATION_MARKER: &str = "...[truncated]";
const REDACTED_FIELDS: [&str; 9] = [
    "access_token",
    "refresh_token",
    "code",
    "code_verifier",
    "state",
    "ticket",
    "cookie",
    "authorization",
    "Authorization",
];

static WRITE_LOCK: Mutex<()> = Mutex::new(());

fn bounded_value(value: &Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > MAX_FIELD_LENGTH => {
            let keep = MAX_FIELD_LENGTH.saturating_sub(TRUNCATION_MARKER.len());
            let mut truncated: String = text.chars().take(keep).collect();
            truncated.push_str(TRUNCATION_MARKER);
            Value::String(truncated)
        }
        Value::Array(items) => Value::Array(items.iter().map(bounded_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), bounded_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn rotate_if_needed(path: &Path, pending_bytes: u64) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len().saturating_add(pending_bytes) < MAX_BYTES {
        return;
    }
    for index in (1..BACKUP_COUNT).rev() {
        let source = path.with_file_name(format!(
            "{}.{index}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("dashboard-auth.log")
        ));
        let destination = path.with_file_name(format!(
            "{}.{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("dashboard-auth.log"),
            index + 1
        ));
        if source.exists() {
            let _ = fs::rename(&source, &destination);
        }
    }
    let backup = path.with_file_name(format!(
        "{}.1",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("dashboard-auth.log")
    ));
    let _ = fs::rename(path, backup);
}

/// Append one audit event; `fields` are bounded and token-like keys are dropped.
pub(super) fn log(root: &Path, event: &str, fields: &[(&str, Value)]) {
    let mut entry = Map::new();
    entry.insert("ts".to_owned(), json!(chrono::Local::now().to_rfc3339()));
    entry.insert("event".to_owned(), json!(event));
    for (key, value) in fields {
        if REDACTED_FIELDS
            .iter()
            .any(|redacted| redacted.eq_ignore_ascii_case(key))
        {
            continue;
        }
        entry.insert((*key).to_owned(), bounded_value(value));
    }
    let mut line = match serde_json::to_string(&Value::Object(entry)) {
        Ok(line) => line,
        Err(_) => return,
    };
    line.push('\n');
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = root.join("logs").join("dashboard-auth.log");
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return;
    }
    rotate_if_needed(&path, line.len() as u64);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_redacts_tokens_truncates_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(MAX_FIELD_LENGTH + 50);
        log(
            dir.path(),
            "login_failure",
            &[
                ("refresh_token", json!("rt-secret")),
                ("Authorization", json!("Bearer secret")),
                ("detail", json!(long)),
                ("nested", json!({"ticket": "t", "reason": "ok"})),
            ],
        );
        let path = dir.path().join("logs").join("dashboard-auth.log");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"event\":\"login_failure\""));
        assert!(raw.contains("...[truncated]"));
        assert!(!raw.contains("rt-secret"));
        assert!(!raw.contains("Bearer secret"));
        // Rotation renames a full log to `.1` and starts a fresh file.
        std::fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        log(dir.path(), "after_rotation", &[("reason", json!("ok"))]);
        assert!(path.metadata().unwrap().len() < 4096);
        assert!(path.with_file_name("dashboard-auth.log.1").exists());
    }
}
