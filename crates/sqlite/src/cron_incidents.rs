//! Durable cron failure incidents, ported from upstream `cron/incidents.py`.
//!
//! Incidents group failures by `(job_id, normalized error signature)` so the same job failing
//! with the same error does not re-ping the operator once acknowledged. Like upstream
//! (`incidents.py:_db_path`, line 55) they live in `<cron dir>/executions.db`, table
//! `cron_incidents` (`_initialize_schema`, lines 80-100). Lifecycle (`INCIDENT_STATES`, line 43):
//! `detected`, `alerted`, `resolved`, `closed`; only `closed` is terminal.
use std::{fs, path::Path};

use hermes_runtime::AdapterError;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

pub const INCIDENT_STATES: [&str; 4] = ["detected", "alerted", "resolved", "closed"];
/// Upstream `MAX_ERROR_CHARS`.
pub const MAX_ERROR_CHARS: usize = 500;
const MAX_SIGNATURE_ERROR_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    pub id: String,
    pub job_id: String,
    pub error_sig: String,
    pub state: String,
    pub failure_type: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub acked_at: Option<String>,
    pub alerted_at: Option<String>,
    pub closed_at: Option<String>,
    pub error: String,
    pub output_file: Option<String>,
}

fn open(cron_dir: &Path) -> Result<Connection, AdapterError> {
    fs::create_dir_all(cron_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(cron_dir, fs::Permissions::from_mode(0o700))?;
    }
    let path = cron_dir.canonicalize()?.join("executions.db");
    let connection = crate::connect(&path)?;
    connection.execute_batch("PRAGMA synchronous=FULL;")?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS cron_incidents (
             id            TEXT PRIMARY KEY,
             job_id        TEXT NOT NULL,
             error_sig     TEXT NOT NULL,
             state         TEXT NOT NULL,
             failure_type  TEXT NOT NULL DEFAULT 'unknown',
             first_seen_at TEXT NOT NULL,
             last_seen_at  TEXT NOT NULL,
             acked_at      TEXT,
             alerted_at    TEXT,
             closed_at     TEXT,
             error         TEXT NOT NULL,
             output_file   TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_cron_incidents_job ON cron_incidents(job_id);
         CREATE INDEX IF NOT EXISTS idx_cron_incidents_state ON cron_incidents(state);",
    )?;
    Ok(connection)
}

fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

/// Upstream `_normalize_error`: collapse whitespace and lowercase.
fn normalize(error: &str) -> String {
    error
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Upstream `_DURATION_RE` -> `#s`: `\b\d+(?:\.\d+)?\s*(?:ms|s|secs?|seconds?|m|mins?|minutes?|h|hrs?|hours?)\b`.
fn mask_durations(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let boundary = i == 0 || !word(chars[i - 1]);
        if boundary && chars[i].is_ascii_digit() {
            let mut j = i;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < chars.len() && chars[j] == '.' && chars[j + 1].is_ascii_digit() {
                j += 1;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
            }
            let mut k = j;
            while k < chars.len() && chars[k].is_whitespace() {
                k += 1;
            }
            let rest: String = chars[k..].iter().take(8).collect();
            // Longest alternative first; each must end on a word boundary.
            const UNITS: [&str; 15] = [
                "seconds", "minutes", "second", "minute", "hours", "secs", "mins", "hrs", "hour",
                "sec", "min", "ms", "hr", "s", "m",
            ];
            let mut matched = None;
            for unit in UNITS.iter().copied().chain(["h"]) {
                if rest.starts_with(unit) {
                    let end = k + unit.chars().count();
                    if end >= chars.len() || !word(chars[end]) {
                        matched = Some(end);
                        break;
                    }
                }
            }
            if let Some(end) = matched {
                out.push_str("#s");
                i = end;
                continue;
            }
            out.extend(&chars[i..j]);
            i = j;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Upstream `_error_signature`: sha256(job_id + normalized error prefix)[:12].
pub fn error_signature(job_id: &str, error: &str) -> String {
    let masked = mask_durations(&normalize(error));
    let normalized: String = masked.chars().take(MAX_SIGNATURE_ERROR_CHARS).collect();
    let mut hasher = Sha256::new();
    hasher.update(job_id.as_bytes());
    hasher.update(normalized.as_bytes());
    hex::encode(hasher.finalize())[..12].to_owned()
}

/// Upstream `_incident_id`: `<job_id[:6]>_<sig>`.
pub fn incident_id(job_id: &str, sig: &str) -> String {
    format!("{}_{sig}", job_id.chars().take(6).collect::<String>())
}

/// Upstream `_classify_failure_type`.
pub fn classify_failure_type(error: &str) -> &'static str {
    let text = normalize(error);
    if text.is_empty() {
        return "unknown";
    }
    let has_word = |word: &str| {
        text.match_indices(word).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + word.len()..].chars().next();
            let wc = |c: char| c.is_alphanumeric() || c == '_';
            !before.is_some_and(wc) && !after.is_some_and(wc)
        })
    };
    let any = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    if has_word("429") || any(&["rate limit", "usage limit", "quota"]) {
        "rate_limit"
    } else if any(&["timeout", "timed out"]) {
        "timeout"
    } else if has_word("401") || any(&["unauthorized", "authentication", "auth"]) {
        "auth"
    } else if any(&["delivery", "deliver", "delivering"]) {
        "delivery"
    } else if any(&["config", "configuration", "validation"]) {
        "config"
    } else if any(&["script", "no_agent"]) {
        "script"
    } else if any(&["agent", "model", "provider", "inference"]) {
        "agent"
    } else {
        "unknown"
    }
}

/// Upstream `upsert_incident`: record or refresh the incident for `job_id` + `error`; returns
/// `(incident_id, is_new)`. `stored_error` is the already-redacted text to persist (upstream
/// force-redacts, lines 128-138); it is bounded to `MAX_ERROR_CHARS`. A closed incident stays
/// closed; a resolved one re-opens as `detected`; a changed error mints a new incident.
pub fn upsert_incident(
    cron_dir: &Path,
    job_id: &str,
    error: &str,
    stored_error: &str,
    failure_type: Option<&str>,
    output_file: Option<&str>,
) -> Result<(String, bool), AdapterError> {
    upsert_incident_at(
        cron_dir,
        job_id,
        error,
        stored_error,
        failure_type,
        output_file,
        &now(),
    )
}

/// [`upsert_incident`] with an explicit timestamp so fake-clock scheduler tests share one clock
/// across incident creation, the reminder cooldown and recovery.
pub fn upsert_incident_at(
    cron_dir: &Path,
    job_id: &str,
    error: &str,
    stored_error: &str,
    failure_type: Option<&str>,
    output_file: Option<&str>,
    timestamp: &str,
) -> Result<(String, bool), AdapterError> {
    let sig = error_signature(job_id, error);
    let id = incident_id(job_id, &sig);
    let stored: String = stored_error.chars().take(MAX_ERROR_CHARS).collect();
    let failure_type = failure_type.unwrap_or_else(|| classify_failure_type(error));
    let stamp = timestamp.to_owned();
    let mut connection = open(cron_dir)?;
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let existing: Option<String> = tx
        .query_row("SELECT state FROM cron_incidents WHERE id=?1", [&id], |r| {
            r.get(0)
        })
        .optional()?;
    let result = if let Some(state) = existing {
        tx.execute(
            "UPDATE cron_incidents
             SET last_seen_at=?1, error=?2, failure_type=?3, output_file=?4,
                 state=CASE WHEN state='resolved' THEN 'detected' ELSE state END,
                 alerted_at=CASE WHEN state='resolved' THEN NULL ELSE alerted_at END,
                 closed_at=CASE WHEN state='resolved' THEN NULL ELSE closed_at END
             WHERE id=?5",
            params![stamp, stored, failure_type, output_file, id],
        )?;
        (id, state == "resolved")
    } else {
        tx.execute(
            "INSERT INTO cron_incidents
             (id, job_id, error_sig, state, failure_type, first_seen_at, last_seen_at, error, output_file)
             VALUES (?1, ?2, ?3, 'detected', ?4, ?5, ?5, ?6, ?7)",
            params![id, job_id, sig, failure_type, stamp, stored, output_file],
        )?;
        (id, true)
    };
    tx.commit()?;
    Ok(result)
}

/// Upstream `set_incident_state`; returns whether anything changed.
pub fn set_incident_state(cron_dir: &Path, id: &str, state: &str) -> Result<bool, AdapterError> {
    set_incident_state_at(cron_dir, id, state, &now())
}

/// [`set_incident_state`] with an explicit timestamp (fake-clock deterministic callers).
pub fn set_incident_state_at(
    cron_dir: &Path,
    id: &str,
    state: &str,
    timestamp: &str,
) -> Result<bool, AdapterError> {
    if !INCIDENT_STATES.contains(&state) {
        return Ok(false);
    }
    let stamp = timestamp.to_owned();
    let mut connection = open(cron_dir)?;
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: Option<String> = tx
        .query_row("SELECT state FROM cron_incidents WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    let changed = match current {
        None => false,
        Some(current) if current == "closed" => false,
        Some(_) if state == "alerted" => {
            tx.execute(
                "UPDATE cron_incidents SET state='alerted', alerted_at=?1 WHERE id=?2",
                params![stamp, id],
            )?;
            true
        }
        Some(current) if current == state => false,
        Some(_) if state == "closed" => {
            tx.execute(
                "UPDATE cron_incidents SET state='closed', closed_at=?1, acked_at=?1
                 WHERE id=?2 AND state != 'closed'",
                params![stamp, id],
            )?;
            true
        }
        Some(_) => {
            tx.execute(
                "UPDATE cron_incidents SET state=?1 WHERE id=?2",
                params![state, id],
            )?;
            true
        }
    };
    tx.commit()?;
    Ok(changed)
}

/// Mark an incident `alerted` only while it is still open (`detected`/`alerted`). A delivery
/// ledger retry that finally sends an earlier failure notice refreshes the alert window without
/// resurrecting an operator `closed` ack or a `resolved` incident (the job recovered before
/// delivery caught up). Returns whether the row changed.
pub fn alert_open_incident_at(
    cron_dir: &Path,
    id: &str,
    timestamp: &str,
) -> Result<bool, AdapterError> {
    let connection = open(cron_dir)?;
    let changed = connection.execute(
        "UPDATE cron_incidents SET state='alerted', alerted_at=?1
         WHERE id=?2 AND state IN ('detected', 'alerted')",
        params![timestamp, id],
    )?;
    Ok(changed == 1)
}

/// Upstream `ack_incident`: close an incident; false when missing or already closed.
pub fn ack_incident(cron_dir: &Path, id: &str) -> Result<bool, AdapterError> {
    set_incident_state(cron_dir, id, "closed")
}

/// Upstream `close_incidents_for_recovered_job`: open incidents become `resolved`.
pub fn close_incidents_for_recovered_job(
    cron_dir: &Path,
    job_id: &str,
) -> Result<usize, AdapterError> {
    close_incidents_for_recovered_job_at(cron_dir, job_id, &now())
}

/// [`close_incidents_for_recovered_job`] with an explicit timestamp.
pub fn close_incidents_for_recovered_job_at(
    cron_dir: &Path,
    job_id: &str,
    timestamp: &str,
) -> Result<usize, AdapterError> {
    let connection = open(cron_dir)?;
    Ok(connection.execute(
        "UPDATE cron_incidents SET state='resolved', closed_at=?1
         WHERE job_id=?2 AND state IN ('detected', 'alerted')",
        params![timestamp, job_id],
    )?)
}

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Incident> {
    Ok(Incident {
        id: r.get("id")?,
        job_id: r.get("job_id")?,
        error_sig: r.get("error_sig")?,
        state: r.get("state")?,
        failure_type: r.get("failure_type")?,
        first_seen_at: r.get("first_seen_at")?,
        last_seen_at: r.get("last_seen_at")?,
        acked_at: r.get("acked_at")?,
        alerted_at: r.get("alerted_at")?,
        closed_at: r.get("closed_at")?,
        error: r.get("error")?,
        output_file: r.get("output_file")?,
    })
}

/// Upstream `list_incidents`: newest activity first, optionally filtered by state. Read-only
/// when the ledger does not exist yet (no file is created by a bare listing).
pub fn list_incidents(cron_dir: &Path, state: Option<&str>) -> Result<Vec<Incident>, AdapterError> {
    if state.is_some_and(|s| !INCIDENT_STATES.contains(&s)) {
        return Ok(Vec::new());
    }
    if !cron_dir.join("executions.db").is_file() {
        return Ok(Vec::new());
    }
    let connection = open(cron_dir)?;
    let mut statement = connection.prepare(
        "SELECT * FROM cron_incidents WHERE (?1 IS NULL OR state=?1)
         ORDER BY julianday(last_seen_at) DESC, last_seen_at DESC, id DESC",
    )?;
    let rows = statement.query_map([state], row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Upstream `get_incident`.
pub fn get_incident(cron_dir: &Path, id: &str) -> Result<Option<Incident>, AdapterError> {
    let connection = open(cron_dir)?;
    Ok(connection
        .query_row("SELECT * FROM cron_incidents WHERE id=?1", [id], row)
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_masks_durations_but_not_status_codes() {
        let a = error_signature("job", "Idle for 603s on 429");
        let b = error_signature("job", "idle  for 12.5 seconds on 429");
        let c = error_signature("job", "idle for 603s on 500");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(incident_id("abcdefgh", &a), format!("abcdef_{a}"));
    }

    #[test]
    fn lifecycle_matches_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        let (id, new) = upsert_incident(&cron, "job1", "boom", "boom", None, None).unwrap();
        assert!(new);
        let (same, new) = upsert_incident(&cron, "job1", "BOOM", "BOOM", None, None).unwrap();
        assert_eq!((same.as_str(), new), (id.as_str(), false));
        assert!(set_incident_state(&cron, &id, "alerted").unwrap());
        assert_eq!(close_incidents_for_recovered_job(&cron, "job1").unwrap(), 1);
        let (_, reopened) = upsert_incident(&cron, "job1", "boom", "boom", None, None).unwrap();
        assert!(reopened);
        let inc = get_incident(&cron, &id).unwrap().unwrap();
        assert_eq!((inc.state.as_str(), inc.alerted_at), ("detected", None));
        assert!(ack_incident(&cron, &id).unwrap());
        assert!(!ack_incident(&cron, &id).unwrap());
        // ack silences repeats: stays closed, and a new error mints a new incident
        upsert_incident(&cron, "job1", "boom", "boom", None, None).unwrap();
        assert_eq!(get_incident(&cron, &id).unwrap().unwrap().state, "closed");
        let (other, new) =
            upsert_incident(&cron, "job1", "different", "different", None, None).unwrap();
        assert!(new && other != id);
        assert_eq!(list_incidents(&cron, Some("closed")).unwrap().len(), 1);

        // Retry alerting only books open incidents: detected -> alerted (re-stamping an existing
        // alert) while resolved and operator-closed rows stay untouched.
        let dir = tempfile::tempdir().unwrap();
        let cron = dir.path().join("cron");
        let (id, _) = upsert_incident(&cron, "job2", "boom", "boom", None, None).unwrap();
        assert!(alert_open_incident_at(&cron, &id, "2030-01-01T10:00:00Z").unwrap());
        let inc = get_incident(&cron, &id).unwrap().unwrap();
        assert_eq!(inc.state, "alerted");
        assert_eq!(inc.alerted_at.as_deref(), Some("2030-01-01T10:00:00Z"));
        assert!(alert_open_incident_at(&cron, &id, "2030-01-01T10:05:00Z").unwrap());
        assert_eq!(
            get_incident(&cron, &id)
                .unwrap()
                .unwrap()
                .alerted_at
                .as_deref(),
            Some("2030-01-01T10:05:00Z")
        );
        close_incidents_for_recovered_job(&cron, "job2").unwrap();
        assert!(!alert_open_incident_at(&cron, &id, "2030-01-01T10:10:00Z").unwrap());
        let inc = get_incident(&cron, &id).unwrap().unwrap();
        assert_eq!(inc.state, "resolved");
        assert_eq!(inc.alerted_at.as_deref(), Some("2030-01-01T10:05:00Z"));
        let (id2, _) = upsert_incident(&cron, "job3", "boom", "boom", None, None).unwrap();
        assert!(ack_incident(&cron, &id2).unwrap());
        assert!(!alert_open_incident_at(&cron, &id2, "2030-01-01T10:10:00Z").unwrap());
        assert_eq!(get_incident(&cron, &id2).unwrap().unwrap().state, "closed");
        assert!(!alert_open_incident_at(&cron, "missing", "2030-01-01T10:10:00Z").unwrap());
    }
}
