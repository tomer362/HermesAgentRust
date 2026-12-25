//! Durable Discord reconnect message-recovery ledger.
//!
//! Ports upstream `plugins/platforms/discord/recovery.py` at commit `403e2102`: a profile-scoped
//! SQLite database (`<profile>/gateway/discord_message_recovery.db`) with completed-message rows,
//! per-channel scan cursors and recovery-scan audit rows, pruned to a 30 day retention window.

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, params};

use crate::connect;

/// Upstream `_DB_FILENAME`.
pub const DISCORD_RECOVERY_DB: &str = "discord_message_recovery.db";
/// Upstream `_RETENTION_DAYS`.
pub const RETENTION_DAYS: i64 = 30;
/// Upstream `_ACTIVE_CLAIM_MINUTES`: a queued/processing claim older than this is abandoned.
pub const ACTIVE_CLAIM_MINUTES: i64 = 10;

fn utc_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// Row identity/metadata for one Discord message seen by the recovery ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryMessage {
    pub message_id: String,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub parent_channel_id: Option<String>,
    pub author_id: String,
    pub created_at: Option<String>,
}

/// Audit row for one recovery scan (`discord_recovery_scans`).
#[derive(Clone, Debug, PartialEq)]
pub struct RecoveryScan {
    pub scan_id: String,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub status: String,
    pub channels: String,
    pub window_seconds: f64,
    pub limit_count: i64,
    pub scanned: i64,
    pub missed: i64,
    pub dispatched: i64,
    pub error: Option<String>,
}

/// Profile-scoped Discord recovery ledger. Clones share the same database path.
#[derive(Clone, Debug)]
pub struct SqliteDiscordRecovery {
    root: PathBuf,
}

impl SqliteDiscordRecovery {
    /// Bind the ledger under the profile root. Nothing is created until the first call.
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Upstream `DiscordRecoveryStore.path()`: `<root>/gateway/discord_message_recovery.db`.
    pub fn path(&self) -> PathBuf {
        self.root.join("gateway").join(DISCORD_RECOVERY_DB)
    }

    fn connection(&self) -> Result<rusqlite::Connection, AdapterError> {
        let path = self.path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(&path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS discord_messages (
                message_id TEXT PRIMARY KEY, channel_id TEXT, thread_id TEXT, parent_channel_id TEXT,
                author_id TEXT, created_at TEXT, status TEXT NOT NULL,
                replied INTEGER NOT NULL DEFAULT 0, emoji_ack INTEGER NOT NULL DEFAULT 0,
                outage_response INTEGER NOT NULL DEFAULT 0, response_message_id TEXT,
                attempts INTEGER NOT NULL DEFAULT 0, last_attempt_at TEXT, last_error TEXT,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS discord_recovery_scans (
                scan_id TEXT PRIMARY KEY, started_at TEXT NOT NULL, completed_at TEXT, status TEXT NOT NULL,
                channels TEXT NOT NULL, window_seconds REAL NOT NULL, limit_count INTEGER NOT NULL,
                scanned INTEGER NOT NULL DEFAULT 0, missed INTEGER NOT NULL DEFAULT 0,
                dispatched INTEGER NOT NULL DEFAULT 0, error TEXT
            );
            CREATE TABLE IF NOT EXISTS discord_recovery_cursors (
                channel_id TEXT PRIMARY KEY, last_message_id TEXT NOT NULL, updated_at TEXT NOT NULL
            );",
        )?;
        self.prune_expired_with(&connection)?;
        Ok(connection)
    }

    fn prune_expired_with(&self, connection: &rusqlite::Connection) -> Result<(), AdapterError> {
        let cutoff = (Utc::now() - ChronoDuration::days(RETENTION_DAYS))
            .to_rfc3339_opts(SecondsFormat::AutoSi, true);
        connection.execute(
            "DELETE FROM discord_messages WHERE updated_at < ?1",
            [cutoff.as_str()],
        )?;
        connection.execute(
            "DELETE FROM discord_recovery_scans WHERE COALESCE(completed_at, started_at) < ?1",
            [cutoff.as_str()],
        )?;
        connection.execute(
            "DELETE FROM discord_recovery_cursors WHERE updated_at < ?1",
            [cutoff.as_str()],
        )?;
        Ok(())
    }

    /// Upstream `_record_discord_message_seen`: insert a row or update an existing one while
    /// preserving `responded` rows and in-flight `queued`/`processing` claims from a scan's
    /// `discovered` write.
    pub fn record_seen(&self, message: &RecoveryMessage, status: &str) -> Result<(), AdapterError> {
        if message.message_id.is_empty() {
            return Ok(());
        }
        let connection = self.connection()?;
        let now = utc_now();
        let existing: Option<(String, String)> = connection
            .query_row(
                "SELECT status, updated_at FROM discord_messages WHERE message_id = ?1",
                [message.message_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let keep = existing
            .as_ref()
            .is_some_and(|(current, _)| current == "responded" || status == "discovered");
        let (final_status, updated_at) = match (&existing, keep) {
            (Some((current, previous)), true) => (current.clone(), previous.clone()),
            _ => (status.to_owned(), now),
        };
        connection.execute(
            "INSERT INTO discord_messages
                (message_id, channel_id, thread_id, parent_channel_id, author_id, created_at, status, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(message_id) DO UPDATE SET
                channel_id = excluded.channel_id,
                thread_id = excluded.thread_id,
                parent_channel_id = excluded.parent_channel_id,
                author_id = excluded.author_id,
                created_at = COALESCE(discord_messages.created_at, excluded.created_at),
                status = ?7,
                updated_at = excluded.updated_at",
            params![
                message.message_id,
                message.channel_id,
                message.thread_id,
                message.parent_channel_id,
                message.author_id,
                message.created_at,
                final_status,
                updated_at,
            ],
        )?;
        Ok(())
    }

    /// Upstream `_record_recovery_attempt`: update status/attempts; only a `queued` transition
    /// increments the lifetime dispatch counter.
    pub fn record_attempt(
        &self,
        message_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), AdapterError> {
        if message_id.is_empty() {
            return Ok(());
        }
        let connection = self.connection()?;
        let now = utc_now();
        let dispatched = i64::from(status == "queued");
        connection.execute(
            "UPDATE discord_messages
                SET status = ?1, attempts = attempts + ?2, last_attempt_at = ?3,
                    last_error = ?4, updated_at = ?3
              WHERE message_id = ?5",
            params![status, dispatched, now, error, message_id],
        )?;
        Ok(())
    }

    /// Upstream `_record_discord_processing_start`.
    pub fn record_processing_start(
        &self,
        message_id: &str,
        emoji_ack: bool,
    ) -> Result<(), AdapterError> {
        if message_id.is_empty() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute(
            "UPDATE discord_messages SET status = 'processing', emoji_ack = ?1, updated_at = ?2
              WHERE message_id = ?3",
            params![i64::from(emoji_ack), utc_now(), message_id],
        )?;
        Ok(())
    }

    /// Upstream `_record_discord_processing_complete`. `outcome` is `"success"`, `"cancelled"`
    /// or `"failed"`; success also marks `replied = 1` so streamed/unanchored finals complete.
    pub fn record_processing_complete(
        &self,
        message_id: &str,
        outcome: &str,
    ) -> Result<(), AdapterError> {
        if message_id.is_empty() {
            return Ok(());
        }
        let connection = self.connection()?;
        let now = utc_now();
        if outcome == "success" {
            connection.execute(
                "UPDATE discord_messages SET status = 'responded', replied = 1, updated_at = ?1
                  WHERE message_id = ?2",
                params![now, message_id],
            )?;
            return Ok(());
        }
        let status = if outcome == "cancelled" {
            "cancelled"
        } else {
            "failed"
        };
        connection.execute(
            "UPDATE discord_messages
                SET status = CASE WHEN status = 'responded' THEN status ELSE ?1 END,
                    updated_at = ?2
              WHERE message_id = ?3",
            params![status, now, message_id],
        )?;
        Ok(())
    }

    /// Upstream `_record_discord_response`: record a send outcome anchored to an inbound message
    /// id, mark `responded` on a successful final send and advance the channel recovery cursor.
    pub fn record_response(
        &self,
        reply_to: &str,
        success: bool,
        response_message_id: Option<&str>,
    ) -> Result<(), AdapterError> {
        if reply_to.is_empty() {
            return Ok(());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let now = utc_now();
        let completed = success;
        let status = if completed { "responded" } else { "failed" };
        transaction.execute(
            "INSERT INTO discord_messages
                (message_id, status, replied, outage_response, response_message_id, updated_at)
             VALUES (?1, ?2, ?3, 0, ?4, ?5)
             ON CONFLICT(message_id) DO UPDATE SET
                status = CASE WHEN ?6 THEN 'responded' ELSE discord_messages.status END,
                replied = CASE WHEN ?6 THEN 1 ELSE discord_messages.replied END,
                outage_response = CASE WHEN ?6 THEN 0 ELSE discord_messages.outage_response END,
                response_message_id = COALESCE(?4, discord_messages.response_message_id),
                updated_at = ?5",
            params![
                reply_to,
                status,
                i64::from(completed),
                response_message_id,
                now,
                i64::from(completed),
            ],
        )?;
        if completed {
            let channel: Option<String> = transaction
                .query_row(
                    "SELECT COALESCE(thread_id, channel_id) FROM discord_messages
                      WHERE message_id = ?1",
                    [reply_to],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if let Some(channel) = channel.filter(|channel| !channel.is_empty()) {
                transaction.execute(
                    "INSERT INTO discord_recovery_cursors (channel_id, last_message_id, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(channel_id) DO UPDATE SET
                        last_message_id = excluded.last_message_id,
                        updated_at = excluded.updated_at",
                    params![channel, reply_to, now],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Upstream `_discord_message_is_persistently_complete`.
    pub fn is_complete(&self, message_id: &str) -> Result<bool, AdapterError> {
        if message_id.is_empty() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let row: Option<(String, i64, i64)> = connection
            .query_row(
                "SELECT status, replied, outage_response FROM discord_messages WHERE message_id = ?1",
                [message_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(row.is_some_and(|(status, replied, outage)| {
            status == "responded" && replied != 0 && outage == 0
        }))
    }

    /// Upstream `_discord_message_has_active_claim`: a recent queued/processing row claims the
    /// message. Takes the cutoff timestamp so tests can pin relative time.
    pub fn has_active_claim(
        &self,
        message_id: &str,
        cutoff_iso: &str,
    ) -> Result<bool, AdapterError> {
        if message_id.is_empty() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let row: Option<(String, String)> = connection
            .query_row(
                "SELECT status, updated_at FROM discord_messages WHERE message_id = ?1",
                [message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.is_some_and(|(status, updated_at)| {
            matches!(status.as_str(), "queued" | "processing") && updated_at.as_str() >= cutoff_iso
        }))
    }

    /// `has_active_claim` at the current time (10 minute expiry window).
    pub fn active_claim(&self, message_id: &str) -> Result<bool, AdapterError> {
        let cutoff = (Utc::now() - ChronoDuration::minutes(ACTIVE_CLAIM_MINUTES))
            .to_rfc3339_opts(SecondsFormat::AutoSi, true);
        self.has_active_claim(message_id, &cutoff)
    }

    /// Upstream `_discord_message_attempts_exhausted`: lifetime dispatch count reached `cap`.
    pub fn attempts_exhausted(&self, message_id: &str, cap: i64) -> Result<bool, AdapterError> {
        if message_id.is_empty() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let attempts: Option<i64> = connection
            .query_row(
                "SELECT attempts FROM discord_messages WHERE message_id = ?1",
                [message_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(attempts.is_some_and(|attempts| attempts >= cap))
    }

    /// Upstream `_discord_recovery_cursor`.
    pub fn cursor(&self, channel_id: &str) -> Result<Option<String>, AdapterError> {
        if channel_id.is_empty() {
            return Ok(None);
        }
        let connection = self.connection()?;
        let row: Option<Option<String>> = connection
            .query_row(
                "SELECT last_message_id FROM discord_recovery_cursors WHERE channel_id = ?1",
                [channel_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(row.flatten().filter(|id| !id.is_empty()))
    }

    /// Upstream `_advance_discord_recovery_cursor`.
    pub fn advance_cursor(&self, channel_id: &str, message_id: &str) -> Result<(), AdapterError> {
        if channel_id.is_empty() || message_id.is_empty() {
            return Ok(());
        }
        let connection = self.connection()?;
        connection.execute(
            "INSERT INTO discord_recovery_cursors (channel_id, last_message_id, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(channel_id) DO UPDATE SET
                last_message_id = excluded.last_message_id,
                updated_at = excluded.updated_at",
            params![channel_id, message_id, utc_now()],
        )?;
        Ok(())
    }

    /// Upstream `_record_recovery_scan_start`.
    pub fn record_scan_start(
        &self,
        scan_id: &str,
        channels_json: &str,
        window_seconds: f64,
        limit_count: i64,
    ) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "INSERT OR REPLACE INTO discord_recovery_scans
                (scan_id, started_at, status, channels, window_seconds, limit_count)
             VALUES (?1, ?2, 'running', ?3, ?4, ?5)",
            params![
                scan_id,
                utc_now(),
                channels_json,
                window_seconds,
                limit_count
            ],
        )?;
        Ok(())
    }

    /// Upstream `_record_recovery_scan_complete`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_scan_complete(
        &self,
        scan_id: &str,
        status: &str,
        scanned: i64,
        missed: i64,
        dispatched: i64,
        error: Option<&str>,
    ) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE discord_recovery_scans
                SET completed_at = ?1, status = ?2, scanned = ?3, missed = ?4,
                    dispatched = ?5, error = ?6
              WHERE scan_id = ?7",
            params![
                utc_now(),
                status,
                scanned,
                missed,
                dispatched,
                error,
                scan_id
            ],
        )?;
        Ok(())
    }

    /// Read a scan row (test/diagnostic helper).
    pub fn scan(&self, scan_id: &str) -> Result<Option<RecoveryScan>, AdapterError> {
        let connection = self.connection()?;
        let row = connection
            .query_row(
                "SELECT scan_id, started_at, completed_at, status, channels, window_seconds,
                        limit_count, scanned, missed, dispatched, error
                   FROM discord_recovery_scans WHERE scan_id = ?1",
                [scan_id],
                |row| {
                    Ok(RecoveryScan {
                        scan_id: row.get(0)?,
                        started_at: row.get(1)?,
                        completed_at: row.get(2)?,
                        status: row.get(3)?,
                        channels: row.get(4)?,
                        window_seconds: row.get(5)?,
                        limit_count: row.get(6)?,
                        scanned: row.get(7)?,
                        missed: row.get(8)?,
                        dispatched: row.get(9)?,
                        error: row.get(10)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }
}

/// Path helper used by gateway adapters and tests.
pub fn discord_recovery_path(profile_root: &Path) -> PathBuf {
    SqliteDiscordRecovery::open(profile_root).path()
}
