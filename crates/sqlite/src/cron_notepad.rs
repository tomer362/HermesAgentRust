//! Per-job durable key/value notepad, stored in the profile's `cron/notepad.db`.
//!
//! Ports `cron/notepad.py`: size caps (128-character keys, 16 KiB values, 64 KiB per job),
//! upsert/get/delete/list and the removal hook. Timestamps use UTC here; upstream renders the
//! configured profile zone.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{OptionalExtension, params};

use crate::connect;
use hermes_runtime::AdapterError;

pub const MAX_VALUE_BYTES: usize = 16 * 1024;
pub const MAX_KEY_CHARS: usize = 128;
pub const MAX_JOB_TOTAL_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum NotepadError {
    #[error("job_id must be non-empty")]
    EmptyJob,
    #[error("key must be non-empty")]
    EmptyKey,
    #[error("key too long (max {MAX_KEY_CHARS} characters)")]
    KeyTooLong,
    #[error("value too large (max {MAX_VALUE_BYTES} bytes per key)")]
    ValueTooLarge,
    #[error(
        "notepad full: job '{job_id}' would exceed {MAX_JOB_TOTAL_BYTES} bytes total; delete unused keys first"
    )]
    JobFull { job_id: String },
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub job_id: String,
    pub key: String,
    pub value: String,
    pub updated_at: String,
}

pub struct CronNotepad {
    db_path: PathBuf,
}

fn notepad_path(root: &Path) -> PathBuf {
    root.join("cron").join("notepad.db")
}

impl CronNotepad {
    pub fn open(root: &Path) -> Result<Self, NotepadError> {
        let cron = root.join("cron");
        fs::create_dir_all(&cron)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&cron)?.permissions();
            if permissions.mode() & 0o077 != 0 {
                permissions.set_mode(0o700);
                fs::set_permissions(&cron, permissions)?;
            }
        }
        let db_path = notepad_path(root);
        let connection = connect(&db_path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS cron_notepad (
                job_id TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (job_id, key)
            );",
        )?;
        Ok(Self { db_path })
    }

    fn validate(job_id: &str, key: &str, value: &str) -> Result<(), NotepadError> {
        if job_id.is_empty() {
            return Err(NotepadError::EmptyJob);
        }
        if key.is_empty() {
            return Err(NotepadError::EmptyKey);
        }
        if key.chars().count() > MAX_KEY_CHARS {
            return Err(NotepadError::KeyTooLong);
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(NotepadError::ValueTooLarge);
        }
        Ok(())
    }

    /// Upsert one key, enforcing the per-value and per-job byte caps inside one transaction so
    /// concurrent writers cannot both pass the cap check.
    pub fn set(&self, job_id: &str, key: &str, value: &str) -> Result<Note, NotepadError> {
        Self::validate(job_id, key, value)?;
        let mut connection = connect(&self.db_path)?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let other_bytes: i64 = transaction.query_row(
            "SELECT COALESCE(SUM(LENGTH(CAST(key AS BLOB)) + LENGTH(CAST(value AS BLOB))), 0)
               FROM cron_notepad WHERE job_id = ?1 AND key <> ?2",
            params![job_id, key],
            |row| row.get(0),
        )?;
        let entry_bytes = key.len() + value.len();
        if other_bytes as usize + entry_bytes > MAX_JOB_TOTAL_BYTES {
            return Err(NotepadError::JobFull {
                job_id: job_id.to_owned(),
            });
        }
        let updated_at = Utc::now().to_rfc3339();
        transaction.execute(
            "INSERT INTO cron_notepad (job_id, key, value, updated_at)
               VALUES (?1, ?2, ?3, ?4)
               ON CONFLICT(job_id, key)
               DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![job_id, key, value, updated_at],
        )?;
        transaction.commit()?;
        Ok(Note {
            job_id: job_id.to_owned(),
            key: key.to_owned(),
            value: value.to_owned(),
            updated_at,
        })
    }

    pub fn get(&self, job_id: &str, key: &str) -> Result<Option<String>, NotepadError> {
        let connection = connect(&self.db_path)?;
        connection
            .query_row(
                "SELECT value FROM cron_notepad WHERE job_id = ?1 AND key = ?2",
                params![job_id, key],
                |row| row.get(0),
            )
            .optional()
            .map_err(NotepadError::from)
    }

    pub fn delete(&self, job_id: &str, key: &str) -> Result<bool, NotepadError> {
        let connection = connect(&self.db_path)?;
        let changed = connection.execute(
            "DELETE FROM cron_notepad WHERE job_id = ?1 AND key = ?2",
            params![job_id, key],
        )?;
        Ok(changed > 0)
    }

    /// All entries for one job, sorted by key.
    pub fn list(&self, job_id: &str) -> Result<Vec<Note>, NotepadError> {
        let connection = connect(&self.db_path)?;
        let mut statement = connection.prepare(
            "SELECT job_id, key, value, updated_at FROM cron_notepad
               WHERE job_id = ?1 ORDER BY key",
        )?;
        let notes = statement.query_map(params![job_id], |row| {
            Ok(Note {
                job_id: row.get(0)?,
                key: row.get(1)?,
                value: row.get(2)?,
                updated_at: row.get(3)?,
            })
        })?;
        notes
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(NotepadError::from)
    }
}

/// Delete every key for one job without creating a missing store. Returns the row count.
pub fn clear_notepad(root: &Path, job_id: &str) -> Result<usize, NotepadError> {
    let path = notepad_path(root);
    if !path.is_file() {
        return Ok(0);
    }
    let connection = connect(&path)?;
    let changed = connection.execute(
        "DELETE FROM cron_notepad WHERE job_id = ?1",
        params![job_id],
    )?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_rejected_set_leaves_the_store_unchanged() {
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let notepad = CronNotepad::open(&root).unwrap();
        let chunk = "x".repeat(MAX_VALUE_BYTES);
        for index in 0..3 {
            notepad.set("job", &format!("k{index}"), &chunk).unwrap();
        }
        let error = notepad.set("job", "overflow", &chunk).unwrap_err();
        assert!(matches!(error, NotepadError::JobFull { .. }));
        assert_eq!(notepad.list("job").unwrap().len(), 3);
        assert!(notepad.get("job", "overflow").unwrap().is_none());
    }
}
