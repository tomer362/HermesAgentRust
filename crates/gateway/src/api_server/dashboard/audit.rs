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
                .filter(|(key, _)| {
                    !REDACTED_FIELDS
                        .iter()
                        .any(|redacted| redacted.eq_ignore_ascii_case(key))
                })
                .map(|(key, value)| (key.clone(), bounded_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Append one audit event; `fields` are bounded and token-like keys are dropped.
pub(super) fn log(root: &Path, event: &str, fields: &[(&str, Value)]) {
    log_with_limits(root, event, fields, MAX_BYTES, BACKUP_COUNT);
}

fn log_with_limits(
    root: &Path,
    event: &str,
    fields: &[(&str, Value)],
    max_bytes: u64,
    backup_count: usize,
) {
    log_with_limits_at(
        root,
        event,
        fields,
        max_bytes,
        backup_count,
        chrono::Utc::now(),
    );
}

fn log_with_limits_at(
    root: &Path,
    event: &str,
    fields: &[(&str, Value)],
    max_bytes: u64,
    backup_count: usize,
    now: chrono::DateTime<chrono::Utc>,
) {
    let mut entry = Map::new();
    entry.insert("ts".to_owned(), json!(now.to_rfc3339()));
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
    rotate_if_needed_with(&path, line.len() as u64, max_bytes, backup_count);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn rotate_if_needed_with(path: &Path, pending_bytes: u64, max_bytes: u64, backup_count: usize) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len().saturating_add(pending_bytes) < max_bytes {
        return;
    }
    if backup_count == 0 {
        let _ = fs::write(path, b"");
        return;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("dashboard-auth.log");
    for index in (1..backup_count).rev() {
        let source = path.with_file_name(format!("{file_name}.{index}"));
        let destination = path.with_file_name(format!("{file_name}.{}", index + 1));
        if source.exists() {
            let _ = fs::rename(&source, &destination);
        }
    }
    let backup = path.with_file_name(format!("{file_name}.1"));
    let _ = fs::rename(path, backup);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_redacts_tokens_truncates_and_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let long = format!("value\"\n{}", "x".repeat(MAX_FIELD_LENGTH + 50));
        log(
            dir.path(),
            "login_failure",
            &[
                ("refresh_token", json!("rt-secret")),
                ("Authorization", json!("Bearer secret")),
                ("detail", json!(long)),
                ("nested", json!({"ticket": "t", "reason": "ok"})),
                ("values", json!([long])),
                ("attempts", json!(3)),
                ("allowed", json!(false)),
            ],
        );
        let path = dir.path().join("logs").join("dashboard-auth.log");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"event\":\"login_failure\""));
        assert!(raw.contains("...[truncated]"));
        assert!(!raw.contains("rt-secret"));
        assert!(!raw.contains("Bearer secret"));
        let line: Value = serde_json::from_str(raw.trim()).unwrap();
        assert!(
            line["ts"]
                .as_str()
                .is_some_and(|ts| chrono::DateTime::parse_from_rfc3339(ts).is_ok())
        );
        assert_eq!(line["attempts"], 3);
        assert_eq!(line["allowed"], false);
        let bounded_detail = line["detail"].as_str().unwrap();
        assert!(bounded_detail.chars().count() <= MAX_FIELD_LENGTH);
        assert!(bounded_detail.ends_with(TRUNCATION_MARKER));
        assert!(
            line["values"][0]
                .as_str()
                .is_some_and(|value| value.ends_with(TRUNCATION_MARKER))
        );
        // Rotation renames a full log to `.1` and starts a fresh file.
        std::fs::write(&path, vec![b'x'; MAX_BYTES as usize]).unwrap();
        log(dir.path(), "after_rotation", &[("reason", json!("ok"))]);
        assert!(path.metadata().unwrap().len() < 4096);
        assert!(path.with_file_name("dashboard-auth.log.1").exists());
    }

    #[test]
    fn pending_write_crossing_cap_rotates_before_appending_and_keeps_three_backups() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("logs").join("dashboard-auth.log");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'x'; 190]).unwrap();
        log_with_limits(root, "login_start", &[("provider", json!("nous"))], 200, 3);
        assert_eq!(
            fs::read(path.with_file_name("dashboard-auth.log.1")).unwrap(),
            vec![b'x'; 190]
        );
        assert!(fs::metadata(&path).unwrap().len() < 200);

        for index in 0..500 {
            log_with_limits(
                root,
                "login_start",
                &[("provider", json!("x".repeat(50))), ("i", json!(index))],
                2000,
                3,
            );
        }
        for index in 1..=3 {
            assert!(
                path.with_file_name(format!("dashboard-auth.log.{index}"))
                    .exists()
            );
        }
        assert!(!path.with_file_name("dashboard-auth.log.4").exists());
        assert!(fs::metadata(&path).unwrap().len() < 2000);
    }

    #[test]
    fn nested_token_keys_are_dropped_and_timestamp_is_injectable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fixed = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        log_with_limits_at(
            root,
            "session_rejected",
            &[
                ("reason", json!("expired")),
                (
                    "nested",
                    json!({
                        "access_token": "nested-secret",
                        "refresh_token": "nested-refresh",
                        "keep": "ok",
                        "deeper": {"ticket": "nested-ticket", "value": "yes"}
                    }),
                ),
            ],
            5 * 1024 * 1024,
            3,
            fixed,
        );
        let raw = fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
        assert!(!raw.contains("nested-secret"));
        assert!(!raw.contains("nested-refresh"));
        assert!(!raw.contains("nested-ticket"));
        let row: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(row["ts"], "2026-01-02T03:04:05+00:00");
        assert_eq!(row["nested"]["keep"], "ok");
        assert_eq!(row["nested"]["deeper"]["value"], "yes");
    }
}
