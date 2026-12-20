//! Durable delivery-obligation ledger for gateway final responses.
//!
//! Mirrors the store half of the pinned `gateway/delivery_ledger.py` and its SQLite coordination
//! verbs (`persistence/sqlite/gateway/_delivery_ledger.py`): an obligation is recorded as
//! `pending` before a send, moves to `attempting` right before the await, and ends `delivered`
//! only on a successful send or `failed` on a definitive rejection. Rows carry the owning
//! process (`owner_pid`, `owner_started_at`) so a boot sweep can claim dead owners' rows, re-stamp
//! them atomically and move them back to `attempting` with a visible redelivery marker. Attempts
//! are capped and stale rows expire to `abandoned`, which is kept briefly before pruning.
//!
//! Owner liveness is probed by the caller (gateway `delivery_ledger.py` style) and passed in as
//! data (`dead_owners`), so no process probe runs inside a store transaction. Redelivery policy
//! (flood waits, reconnect-only rows, dead targets and backoff tiers) lives beside the ledger in
//! `hermes-gateway`; the flood helpers needed by the sweeps live here as well.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use hermes_runtime::AdapterError;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::connect;

/// Upstream `MAX_ATTEMPTS`.
pub const MAX_ATTEMPTS: u32 = 3;
/// Upstream `STALE_AFTER_SECONDS`: a row older than this expires.
pub const STALE_AFTER_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// How long a terminal `abandoned`/`delivered` row is kept by the legacy `prune`.
pub const ABANDONED_RETENTION_SECONDS: f64 = 24.0 * 60.0 * 60.0;
/// Upstream `OBLIGATION_RETENTION_SECONDS`: terminal rows kept before `record_obligation` prunes.
pub const OBLIGATION_RETENTION_SECONDS: f64 = 7.0 * 24.0 * 60.0 * 60.0;
/// Upstream `OBLIGATION_MAX_ROWS`: rows kept by `record_obligation`'s prune.
pub const MAX_ROWS: i64 = 500;
/// Error text stored on a ledger row (`error[:500]` upstream).
pub const MAX_ERROR_CHARS: usize = 500;

/// Upstream `RECOVERED_MARKER`: a boot recovery left the row `attempting`/`failed`.
pub const RECOVERED_MARKER: &str =
    "♻️ Recovered reply — the gateway restarted during delivery, so this may be a duplicate:\n\n";
/// Upstream `RECONNECTED_MARKER`: an adapter reconnect replay of a live owner's failed row.
pub const RECONNECTED_MARKER: &str = "♻️ Recovered reply — the messaging platform reconnected after the original \
delivery failed, so this may be a duplicate:\n\n";
/// Upstream `FLOOD_MARKER`: a rate-limited redelivery.
pub const FLOOD_MARKER: &str = "♻️ Recovered reply — the messaging platform's rate limit refused the original, so part of \
it may already have arrived above:\n\n";

/// Upstream `FLOOD_ERROR_PREFIX`.
pub const FLOOD_ERROR_PREFIX: &str = "flood_control:";
/// Upstream `FLOOD_RETRY_DEFAULT_SECONDS`.
pub const FLOOD_RETRY_DEFAULT_SECONDS: f64 = 60.0;
/// Upstream `FLOOD_RETRY_CAP_SECONDS`.
pub const FLOOD_RETRY_CAP_SECONDS: f64 = 15.0 * 60.0;
/// Upstream `FLOOD_RETRY_SLACK_SECONDS`.
pub const FLOOD_RETRY_SLACK_SECONDS: f64 = 2.0;

fn raw_flood_regex() -> &'static Regex {
    static RAW_FLOOD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RAW_FLOOD.get_or_init(|| {
        Regex::new(r"(?i)flood control exceeded.*?retry in\s+(\d+(?:\.\d+)?)")
            .expect("valid raw flood regex")
    })
}

fn raw_flood_wait(text: &str) -> Option<f64> {
    raw_flood_regex()
        .captures(text)
        .and_then(|captures| captures.get(1))
        .and_then(|value| value.as_str().parse::<f64>().ok())
}

/// Upstream `is_flood_error`: the adapters' fail-closed `flood_control:<seconds>` result, or a row
/// still carrying the platform's own flood wording.
pub fn is_flood_error(error: &str) -> bool {
    let text = error.trim().to_ascii_lowercase();
    text.starts_with(FLOOD_ERROR_PREFIX) || raw_flood_wait(&text).is_some()
}

/// Upstream `flood_wait_seconds`: the wait the platform asked for, or `default` when unreadable.
pub fn flood_wait_seconds(error: &str) -> f64 {
    let text = error.trim().to_ascii_lowercase();
    let wait = if let Some(rest) = text.strip_prefix(FLOOD_ERROR_PREFIX) {
        rest.trim()
            .parse::<f64>()
            .unwrap_or(FLOOD_RETRY_DEFAULT_SECONDS)
    } else {
        raw_flood_wait(&text).unwrap_or(FLOOD_RETRY_DEFAULT_SECONDS)
    };
    if wait > 0.0 && wait.is_finite() {
        wait
    } else {
        FLOOD_RETRY_DEFAULT_SECONDS
    }
}

/// Upstream `flood_retry_delay`: capped wait plus slack so a timer lands after the deadline.
pub fn flood_retry_delay(seconds: f64) -> f64 {
    let wait = if seconds.is_finite() {
        seconds
    } else {
        FLOOD_RETRY_DEFAULT_SECONDS
    };
    wait.clamp(0.0, FLOOD_RETRY_CAP_SECONDS) + FLOOD_RETRY_SLACK_SECONDS
}

/// Upstream `flood_not_before`: `updated_at` plus the platform's requested wait.
pub fn flood_not_before(updated_at: f64, last_error: &str) -> f64 {
    updated_at + flood_wait_seconds(last_error)
}

fn stored_error(error: &str) -> Option<String> {
    if error.is_empty() {
        None
    } else {
        Some(error.chars().take(MAX_ERROR_CHARS).collect())
    }
}

fn normalized_profile(profile: Option<&str>) -> String {
    match profile {
        Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
        _ => "default".to_owned(),
    }
}

fn expected_profile(profile: Option<&str>) -> String {
    match profile {
        None => "default".to_owned(),
        Some(value) if value.is_empty() || value == "default" => "default".to_owned(),
        Some(value) => value.to_owned(),
    }
}

fn target_string(platform: &str, chat_id: &str, thread_id: Option<&str>) -> String {
    let mut out = String::from(platform);
    if !chat_id.is_empty() {
        out.push(':');
        out.push_str(chat_id);
        if let Some(thread_id) = thread_id {
            out.push(':');
            out.push_str(thread_id);
        }
    }
    out
}

/// One delivery-obligation state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryState {
    Pending,
    Attempting,
    Delivered,
    Failed,
    Abandoned,
}

impl DeliveryState {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "attempting" => Self::Attempting,
            "delivered" => Self::Delivered,
            "failed" => Self::Failed,
            "abandoned" => Self::Abandoned,
            _ => return None,
        })
    }
}

/// The calling process as a ledger owner: its pid and its process start time fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OwnerStamp {
    pub pid: i64,
    pub started_at: Option<i64>,
}

/// An owner stamp as stored on a row, NULLs kept; rows match it with `IS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RecordedOwner {
    pub pid: Option<i64>,
    pub started_at: Option<i64>,
}

/// One stored delivery obligation.
#[derive(Clone, Debug, PartialEq)]
pub struct DeliveryLedgerRecord {
    pub id: String,
    pub target: String,
    pub job_id: Option<String>,
    pub state: DeliveryState,
    pub attempts: u32,
    pub created_at: f64,
    pub updated_at: f64,
    pub last_error: Option<String>,
    pub next_attempt_at: Option<f64>,
    pub owner_pid: Option<i64>,
    pub owner_started_at: Option<i64>,
    pub adapter_profile: Option<String>,
    pub session_key: Option<String>,
    pub platform: Option<String>,
    pub chat_id: Option<String>,
    pub thread_id: Option<String>,
    pub content: Option<String>,
}

/// Input for recording a full obligation (`record_obligation`).
#[derive(Clone, Debug)]
pub struct NewObligation<'a> {
    pub obligation_id: &'a str,
    pub target: &'a str,
    pub job_id: Option<&'a str>,
    pub session_key: &'a str,
    pub platform: &'a str,
    pub chat_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub content: &'a str,
    pub adapter_profile: Option<&'a str>,
    pub owner: OwnerStamp,
}

/// Input for adopting a crash-left reply (`record_crash_left_reply`).
#[derive(Clone, Debug)]
pub struct CrashLeftReply<'a> {
    pub obligation_id: &'a str,
    pub session_key: &'a str,
    pub platform: &'a str,
    pub chat_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub content: &'a str,
    pub since: f64,
    pub adapter_profile: Option<&'a str>,
    pub now: f64,
}

/// An obligation a sweep claimed or adopted.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimedObligation {
    pub obligation_id: String,
    pub session_key: String,
    pub platform: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub content: String,
    pub profile: String,
    pub attempts: u32,
    pub needs_marker: bool,
    pub marker: Option<String>,
    pub runtime_recovery: bool,
    pub last_error: Option<String>,
    pub adopted: bool,
    pub not_before: Option<f64>,
}

/// A failed row of one owner as `list_owned_failed_obligations` reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct FailedObligationRow {
    pub platform: String,
    pub adapter_profile: Option<String>,
    pub updated_at: f64,
    pub last_error: Option<String>,
    pub attempts: u32,
    pub created_at: f64,
}

/// A failed row of one owner/platform/profile as the runtime sweep candidate read sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryCandidate {
    pub obligation_id: String,
    pub updated_at: f64,
    pub last_error: Option<String>,
    pub attempts: u32,
}

/// A retry candidate with the deadline the caller computed; the claim re-checks it unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryDue {
    pub obligation_id: String,
    pub updated_at: f64,
    pub last_error: Option<String>,
    pub attempts: u32,
    pub not_before: f64,
}

/// Profile-scoped delivery ledger beside the session database.
#[derive(Clone, Debug)]
pub struct SqliteDeliveryLedger {
    db_path: PathBuf,
}

const SELECT: &str = "SELECT id, target, job_id, state, attempts, created_at, updated_at, \
     last_error, next_attempt_at, owner_pid, owner_started_at, adapter_profile, \
     session_key, platform, chat_id, thread_id, content FROM delivery_ledger";

fn record(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeliveryLedgerRecord> {
    let state: String = row.get(3)?;
    let state = DeliveryState::parse(&state).ok_or_else(|| {
        rusqlite::Error::InvalidParameterName(format!("unknown ledger state: {state}"))
    })?;
    Ok(DeliveryLedgerRecord {
        id: row.get(0)?,
        target: row.get(1)?,
        job_id: row.get(2)?,
        state,
        attempts: row.get::<_, i64>(4)? as u32,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        last_error: row.get(7)?,
        next_attempt_at: row.get(8)?,
        owner_pid: row.get(9)?,
        owner_started_at: row.get(10)?,
        adapter_profile: row.get(11)?,
        session_key: row.get(12)?,
        platform: row.get(13)?,
        chat_id: row.get(14)?,
        thread_id: row.get(15)?,
        content: row.get(16)?,
    })
}

/// A row read by the sweep/candidate queries, with its legacy target fallback intact.
struct SweepRow {
    id: String,
    session_key: Option<String>,
    platform: Option<String>,
    chat_id: Option<String>,
    thread_id: Option<String>,
    content: Option<String>,
    state: String,
    attempts: i64,
    created_at: f64,
    owner_pid: Option<i64>,
    owner_started_at: Option<i64>,
    adapter_profile: Option<String>,
    last_error: Option<String>,
    updated_at: f64,
    target: String,
}

const SWEEP_SELECT: &str = "SELECT id, session_key, platform, chat_id, thread_id, content, state, \
     attempts, created_at, owner_pid, owner_started_at, adapter_profile, last_error, updated_at, \
     target FROM delivery_ledger";

fn sweep_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SweepRow> {
    Ok(SweepRow {
        id: row.get(0)?,
        session_key: row.get(1)?,
        platform: row.get(2)?,
        chat_id: row.get(3)?,
        thread_id: row.get(4)?,
        content: row.get(5)?,
        state: row.get(6)?,
        attempts: row.get(7)?,
        created_at: row.get(8)?,
        owner_pid: row.get(9)?,
        owner_started_at: row.get(10)?,
        adapter_profile: row.get(11)?,
        last_error: row.get(12)?,
        updated_at: row.get(13)?,
        target: row.get(14)?,
    })
}

impl SweepRow {
    fn platform_name(&self) -> String {
        match self.platform.as_deref() {
            Some(platform) if !platform.is_empty() => platform.to_owned(),
            _ => self
                .target
                .split(':')
                .next()
                .unwrap_or(self.target.as_str())
                .to_owned(),
        }
    }

    fn chat_id_value(&self) -> String {
        match self.chat_id.as_deref() {
            Some(chat_id) if !chat_id.is_empty() => chat_id.to_owned(),
            _ => self
                .target
                .split_once(':')
                .map(|(_, rest)| rest.to_owned())
                .unwrap_or_default(),
        }
    }

    fn profile_value(&self) -> String {
        self.adapter_profile
            .clone()
            .unwrap_or_else(|| "default".to_owned())
    }

    fn session_key_value(&self) -> String {
        self.session_key.clone().unwrap_or_default()
    }

    fn content_value(&self) -> String {
        self.content.clone().unwrap_or_default()
    }

    fn claimed(
        &self,
        attempts: u32,
        needs_marker: bool,
        marker: Option<&str>,
        runtime_recovery: bool,
        last_error: Option<String>,
    ) -> ClaimedObligation {
        ClaimedObligation {
            obligation_id: self.id.clone(),
            session_key: self.session_key_value(),
            platform: self.platform_name(),
            chat_id: self.chat_id_value(),
            thread_id: self.thread_id.clone(),
            content: self.content_value(),
            profile: self.profile_value(),
            attempts,
            needs_marker,
            marker: if needs_marker {
                marker.map(str::to_owned)
            } else {
                None
            },
            runtime_recovery,
            last_error,
            adopted: false,
            not_before: None,
        }
    }
}

fn prune_unlocked(connection: &Connection, now: f64) -> rusqlite::Result<()> {
    connection.execute(
        "DELETE FROM delivery_ledger
         WHERE state IN ('delivered', 'abandoned') AND updated_at < ?1",
        [now - OBLIGATION_RETENTION_SECONDS],
    )?;
    let total: i64 =
        connection.query_row("SELECT COUNT(*) FROM delivery_ledger", [], |row| row.get(0))?;
    if total > MAX_ROWS {
        connection.execute(
            "DELETE FROM delivery_ledger WHERE id IN (
                 SELECT id FROM delivery_ledger
                 ORDER BY CASE state
                            WHEN 'delivered' THEN 0
                            WHEN 'abandoned' THEN 1
                            ELSE 2
                          END, updated_at ASC
                 LIMIT ?1)",
            [total - MAX_ROWS],
        )?;
    }
    Ok(())
}

impl SqliteDeliveryLedger {
    /// Bind the ledger under `root`. Nothing is created until the first write.
    pub fn open(root: PathBuf) -> Self {
        Self {
            db_path: root.join("sessions.sqlite3"),
        }
    }

    fn connection(&self) -> Result<Connection, AdapterError> {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = connect(&self.db_path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS delivery_ledger (
                id TEXT PRIMARY KEY NOT NULL,
                target TEXT NOT NULL,
                job_id TEXT,
                state TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL,
                last_error TEXT,
                next_attempt_at REAL,
                owner_pid INTEGER,
                owner_started_at INTEGER,
                adapter_profile TEXT,
                session_key TEXT,
                platform TEXT,
                chat_id TEXT,
                thread_id TEXT,
                content TEXT
            );
            CREATE INDEX IF NOT EXISTS delivery_ledger_due
                ON delivery_ledger(state, next_attempt_at);",
        )?;
        // Migrate a table written before owner/profile/obligation columns existed.
        let existing: HashSet<String> = {
            let mut statement = connection.prepare("PRAGMA table_info(delivery_ledger)")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
            rows.collect::<Result<_, _>>()?
        };
        for (column, declaration) in [
            ("owner_pid", "INTEGER"),
            ("owner_started_at", "INTEGER"),
            ("adapter_profile", "TEXT"),
            ("session_key", "TEXT"),
            ("platform", "TEXT"),
            ("chat_id", "TEXT"),
            ("thread_id", "TEXT"),
            ("content", "TEXT"),
        ] {
            if !existing.contains(column) {
                connection.execute_batch(&format!(
                    "ALTER TABLE delivery_ledger ADD COLUMN {column} {declaration}"
                ))?;
            }
        }
        Ok(connection)
    }

    fn existing(&self) -> Result<Option<Connection>, AdapterError> {
        if !self.db_path.exists() {
            return Ok(None);
        }
        Ok(Some(self.connection()?))
    }

    /// `record_obligation`: insert or replace a `pending` row with 0 attempts, stamped to `owner`
    /// (the profile is trimmed, `default` when unset), then prune old/settled rows in the same
    /// write.
    pub fn record_obligation(
        &self,
        obligation: &NewObligation<'_>,
        now: f64,
    ) -> Result<(), AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let profile = normalized_profile(obligation.adapter_profile);
        transaction.execute(
            "INSERT OR REPLACE INTO delivery_ledger(
                id, target, job_id, state, attempts, created_at, updated_at,
                owner_pid, owner_started_at, last_error, next_attempt_at,
                adapter_profile, session_key, platform, chat_id, thread_id, content)
             VALUES (?1, ?2, ?3, 'pending', 0, ?4, ?4, ?5, ?6, NULL, NULL,
                     ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                obligation.obligation_id,
                obligation.target,
                obligation.job_id,
                now,
                obligation.owner.pid,
                obligation.owner.started_at,
                profile,
                obligation.session_key,
                obligation.platform,
                obligation.chat_id,
                obligation.thread_id,
                obligation.content,
            ],
        )?;
        prune_unlocked(&transaction, now)?;
        transaction.commit()?;
        Ok(())
    }

    /// Legacy `record`: insert a `pending` row for this process, or leave an existing row
    /// untouched. Returns whether a new row was created.
    pub fn record(
        &self,
        id: &str,
        target: &str,
        job_id: Option<&str>,
        now: f64,
    ) -> Result<bool, AdapterError> {
        let connection = self.connection()?;
        let platform = target.split(':').next().unwrap_or(target);
        let chat_id = target
            .split_once(':')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default();
        let owner_pid = i64::from(std::process::id());
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO delivery_ledger(
                id, target, job_id, state, attempts, created_at, updated_at,
                owner_pid, adapter_profile, session_key, platform, chat_id, content)
             VALUES (?1, ?2, ?3, 'pending', 0, ?4, ?4, ?5, 'default', '', ?6, ?7, '')",
            params![id, target, job_id, now, owner_pid, platform, chat_id],
        )?;
        Ok(inserted == 1)
    }

    /// `record_crash_left_reply`: insert-or-ignore an unowned `attempting` row unless a row with
    /// this session key and content was created at or after `since`.
    pub fn record_crash_left_reply(
        &self,
        reply: &CrashLeftReply<'_>,
    ) -> Result<bool, AdapterError> {
        let connection = self.connection()?;
        let profile = normalized_profile(reply.adapter_profile);
        let target = target_string(reply.platform, reply.chat_id, reply.thread_id);
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO delivery_ledger(
                id, target, job_id, state, attempts, created_at, updated_at,
                owner_pid, owner_started_at, last_error, next_attempt_at,
                adapter_profile, session_key, platform, chat_id, thread_id, content)
             SELECT ?1, ?2, NULL, 'attempting', 0, ?9, ?9, NULL, NULL, NULL, NULL,
                    ?10, ?3, ?4, ?5, ?6, ?7
             WHERE NOT EXISTS (
                SELECT 1 FROM delivery_ledger
                WHERE session_key = ?3 AND content = ?7 AND created_at >= ?8)",
            params![
                reply.obligation_id,
                target,
                reply.session_key,
                reply.platform,
                reply.chat_id,
                reply.thread_id,
                reply.content,
                reply.since,
                reply.now,
                profile,
            ],
        )?;
        Ok(inserted == 1)
    }

    /// `mark_attempting`: count one attempt and move the row to `attempting`.
    pub fn mark_attempting(&self, id: &str, now: f64) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'attempting', attempts = attempts + 1, updated_at = ?2,
                 next_attempt_at = NULL
             WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// `mark_obligation_attempting`: state `attempting`, `updated_at` now, error cleared.
    pub fn mark_obligation_attempting(&self, id: &str, now: f64) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'attempting', updated_at = ?2, last_error = NULL,
                 next_attempt_at = NULL
             WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// `mark_delivered`: only a successful send reaches this state.
    pub fn mark_delivered(&self, id: &str, now: f64) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'delivered', updated_at = ?2, last_error = NULL,
                 next_attempt_at = NULL
             WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// `mark_obligation_delivered`: state `delivered`, `updated_at` now, error cleared.
    pub fn mark_obligation_delivered(&self, id: &str, now: f64) -> Result<(), AdapterError> {
        self.mark_delivered(id, now)
    }

    /// `mark_failed`: record the rejection and its retry time; the third attempt abandons the row.
    pub fn mark_failed(
        &self,
        id: &str,
        error: &str,
        next_attempt_at: Option<f64>,
        now: f64,
    ) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        let attempts: Option<i64> = connection
            .query_row(
                "SELECT attempts FROM delivery_ledger WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(attempts) = attempts else {
            return Ok(());
        };
        let state = if attempts >= i64::from(MAX_ATTEMPTS) {
            "abandoned"
        } else {
            "failed"
        };
        let error = stored_error(error);
        connection.execute(
            "UPDATE delivery_ledger
             SET state = ?2, updated_at = ?3, last_error = ?4, next_attempt_at = ?5
             WHERE id = ?1",
            params![id, state, now, error, next_attempt_at],
        )?;
        Ok(())
    }

    /// `mark_obligation_failed`: state `failed`, `updated_at` now, error cut to 500 characters
    /// (`NULL` when empty). The attempt cap is enforced by the sweeps, not here.
    pub fn mark_obligation_failed(
        &self,
        id: &str,
        error: &str,
        now: f64,
    ) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'failed', updated_at = ?2, last_error = ?3, next_attempt_at = NULL
             WHERE id = ?1",
            params![id, now, stored_error(error)],
        )?;
        Ok(())
    }

    /// `mark_abandoned`: give up without another attempt.
    pub fn mark_abandoned(&self, id: &str, now: f64) -> Result<(), AdapterError> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'abandoned', updated_at = ?2, next_attempt_at = NULL
             WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// Rows that are due for delivery now, oldest first.
    pub fn due(&self, now: f64, limit: u32) -> Result<Vec<DeliveryLedgerRecord>, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(&format!(
            "{SELECT} WHERE state IN ('pending', 'failed') \
             AND (next_attempt_at IS NULL OR next_attempt_at <= ?1) \
             ORDER BY created_at ASC LIMIT ?2"
        ))?;
        let rows = statement.query_map(params![now, limit], record)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AdapterError::from)
    }

    /// Every stored row, oldest first.
    pub fn list(&self) -> Result<Vec<DeliveryLedgerRecord>, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(&format!("{SELECT} ORDER BY created_at ASC"))?;
        let rows = statement.query_map([], record)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AdapterError::from)
    }

    /// One row by id.
    pub fn get(&self, id: &str) -> Result<Option<DeliveryLedgerRecord>, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(None);
        };
        connection
            .query_row(&format!("{SELECT} WHERE id = ?1"), [id], record)
            .optional()
            .map_err(AdapterError::from)
    }

    /// `recover_interrupted`: a row left `attempting` by a dead gateway becomes `failed` with a
    /// retry time, since the platform may or may not have accepted it.
    pub fn recover_interrupted(&self, now: f64) -> Result<u32, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(0);
        };
        let updated = connection.execute(
            "UPDATE delivery_ledger
             SET state = 'failed', updated_at = ?1, next_attempt_at = ?1,
                 last_error = 'gateway restarted during delivery; the platform may have accepted it'
             WHERE state = 'attempting'",
            [now],
        )?;
        Ok(updated as u32)
    }

    /// Expire stale rows to `abandoned`, then prune old delivered/abandoned rows.
    pub fn prune(&self, now: f64) -> Result<(), AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(());
        };
        connection.execute(
            "UPDATE delivery_ledger
             SET state = 'abandoned', updated_at = ?1, next_attempt_at = NULL
             WHERE state IN ('pending', 'failed', 'attempting') AND updated_at < ?2",
            params![now, now - STALE_AFTER_SECONDS],
        )?;
        connection.execute(
            "DELETE FROM delivery_ledger
             WHERE state IN ('delivered', 'abandoned') AND updated_at < ?1",
            [now - ABANDONED_RETENTION_SECONDS],
        )?;
        Ok(())
    }

    /// `list_obligation_owners`: distinct owner stamps of rows still awaiting delivery.
    pub fn list_obligation_owners(&self) -> Result<HashSet<RecordedOwner>, AdapterError> {
        let Some(connection) = self.existing()? else {
            return Ok(HashSet::new());
        };
        let mut statement = connection.prepare(
            "SELECT DISTINCT owner_pid, owner_started_at FROM delivery_ledger
             WHERE state IN ('pending', 'attempting', 'failed')",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(RecordedOwner {
                pid: row.get(0)?,
                started_at: row.get(1)?,
            })
        })?;
        rows.collect::<Result<HashSet<_>, _>>()
            .map_err(AdapterError::from)
    }

    /// `release_runtime_obligation_claim`: return an unsent runtime claim to `failed` without
    /// spending an attempt, fail-closed to the exact process instance and `attempting` state.
    pub fn release_runtime_obligation_claim(
        &self,
        id: &str,
        error: &str,
        owner: OwnerStamp,
        now: f64,
    ) -> Result<bool, AdapterError> {
        if owner.started_at.is_none() {
            return Ok(false);
        }
        let connection = self.connection()?;
        let updated = connection.execute(
            "UPDATE delivery_ledger
             SET state = 'failed',
                 attempts = CASE WHEN attempts > 0 THEN attempts - 1 ELSE 0 END,
                 updated_at = ?1, last_error = ?2
             WHERE id = ?3 AND state = 'attempting'
               AND owner_pid IS ?4 AND owner_started_at IS ?5",
            params![now, stored_error(error), id, owner.pid, owner.started_at],
        )?;
        Ok(updated > 0)
    }

    /// `list_owned_failed_obligations`: `failed` rows stamped exactly to `owner`.
    pub fn list_owned_failed_obligations(
        &self,
        owner: OwnerStamp,
    ) -> Result<Vec<FailedObligationRow>, AdapterError> {
        if owner.started_at.is_none() {
            return Ok(Vec::new());
        }
        let Some(connection) = self.existing()? else {
            return Ok(Vec::new());
        };
        let mut statement = connection.prepare(&format!(
            "{SWEEP_SELECT} WHERE state = 'failed' AND owner_pid IS ?1 AND owner_started_at IS ?2"
        ))?;
        let rows = statement.query_map(params![owner.pid, owner.started_at], sweep_row)?;
        let rows = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|row| FailedObligationRow {
                platform: row.platform_name(),
                adapter_profile: row.adapter_profile,
                updated_at: row.updated_at,
                last_error: row.last_error,
                attempts: row.attempts.max(0) as u32,
                created_at: row.created_at,
            })
            .collect())
    }

    /// `list_runtime_retry_candidates`: `failed` rows on `platform` stamped exactly to `owner`
    /// with the expected profile.
    pub fn list_runtime_retry_candidates(
        &self,
        platform: &str,
        profile: Option<&str>,
        owner: OwnerStamp,
    ) -> Result<Vec<RetryCandidate>, AdapterError> {
        if owner.started_at.is_none() {
            return Ok(Vec::new());
        }
        let Some(connection) = self.existing()? else {
            return Ok(Vec::new());
        };
        let expected = expected_profile(profile);
        let mut statement = connection.prepare(&format!(
            "{SWEEP_SELECT} WHERE state = 'failed' AND platform = ?1"
        ))?;
        let rows = statement.query_map([platform], sweep_row)?;
        let rows = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|row| {
                row.adapter_profile.as_deref() == Some(expected.as_str())
                    && row.owner_pid == Some(owner.pid)
                    && row.owner_started_at == owner.started_at
            })
            .map(|row| RetryCandidate {
                obligation_id: row.id,
                updated_at: row.updated_at,
                last_error: row.last_error,
                attempts: row.attempts.max(0) as u32,
            })
            .collect())
    }

    /// `sweep_recoverable_obligations`: claim undelivered rows of dead owners, guarded on the
    /// previous owner stamp. Exhausted/stale rows become `abandoned`; a flood row still inside its
    /// wait is adopted without spending an attempt; platforms/targets this boot cannot send on are
    /// left alone.
    pub fn sweep_recoverable_obligations(
        &self,
        now: f64,
        deliverable_platforms: Option<&HashSet<String>>,
        deliverable_targets: Option<&HashSet<(String, Option<String>)>>,
        owner: OwnerStamp,
        dead_owners: &HashSet<RecordedOwner>,
    ) -> Result<Vec<ClaimedObligation>, AdapterError> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut statement = transaction.prepare(&format!(
                "{SWEEP_SELECT} WHERE state IN ('pending', 'attempting', 'failed') \
                 ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = statement.query_map([], sweep_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut claimed = Vec::new();
        for row in rows {
            let recorded = RecordedOwner {
                pid: row.owner_pid,
                started_at: row.owner_started_at,
            };
            if !dead_owners.contains(&recorded) {
                continue;
            }
            if row.attempts >= i64::from(MAX_ATTEMPTS)
                || (now - row.created_at) > STALE_AFTER_SECONDS
            {
                transaction.execute(
                    "UPDATE delivery_ledger SET state = 'abandoned', updated_at = ?1 WHERE id = ?2",
                    params![now, row.id],
                )?;
                continue;
            }
            let platform = row.platform_name();
            if let Some(deliverable) = deliverable_platforms
                && !deliverable.contains(&platform)
            {
                continue;
            }
            if let Some(deliverable) = deliverable_targets
                && !deliverable.contains(&(platform.clone(), row.adapter_profile.clone()))
            {
                continue;
            }
            let last_error_text = row.last_error.as_deref().unwrap_or("");
            let flood_row = row.state == "failed" && is_flood_error(last_error_text);
            let flood_deadline =
                flood_row.then(|| flood_not_before(row.updated_at, last_error_text));
            if let Some(deadline) = flood_deadline
                && now < deadline
            {
                let updated = transaction.execute(
                    "UPDATE delivery_ledger
                     SET owner_pid = ?1, owner_started_at = ?2,
                         adapter_profile = COALESCE(adapter_profile, 'default')
                     WHERE id = ?3 AND (owner_pid IS ?4 OR owner_pid = ?4)",
                    params![owner.pid, owner.started_at, row.id, row.owner_pid],
                )?;
                if updated > 0 {
                    let mut adoption =
                        row.claimed(row.attempts.max(0) as u32, false, None, false, None);
                    adoption.adopted = true;
                    adoption.not_before = Some(deadline);
                    claimed.push(adoption);
                }
                continue;
            }
            let updated = transaction.execute(
                "UPDATE delivery_ledger
                 SET owner_pid = ?1, owner_started_at = ?2, attempts = attempts + 1,
                     updated_at = ?3, adapter_profile = COALESCE(adapter_profile, 'default'),
                     state = 'attempting',
                     last_error = CASE WHEN ?4 THEN NULL ELSE last_error END
                 WHERE id = ?5 AND (owner_pid IS ?6 OR owner_pid = ?6)",
                params![
                    owner.pid,
                    owner.started_at,
                    now,
                    i64::from(flood_row),
                    row.id,
                    row.owner_pid,
                ],
            )?;
            if updated > 0 {
                let needs_marker = row.state != "pending" || row.attempts > 0;
                let marker = if flood_row { Some(FLOOD_MARKER) } else { None };
                claimed.push(row.claimed(
                    (row.attempts + 1).max(0) as u32,
                    needs_marker,
                    marker,
                    false,
                    None,
                ));
            }
        }
        transaction.commit()?;
        Ok(claimed)
    }

    /// `sweep_failed_obligations_for_runtime`: claim this process's failed rows due for another
    /// send on one adapter, each guarded by the prior owner stamp/state and candidate fields.
    pub fn sweep_failed_obligations_for_runtime(
        &self,
        platform: &str,
        now: f64,
        profile: Option<&str>,
        owner: OwnerStamp,
        due: &[RetryDue],
    ) -> Result<Vec<ClaimedObligation>, AdapterError> {
        if owner.started_at.is_none() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let expected = expected_profile(profile);
        let rows = {
            let mut statement = transaction.prepare(&format!(
                "{SWEEP_SELECT} WHERE state = 'failed' AND platform = ?1"
            ))?;
            let rows = statement.query_map([platform], sweep_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let current: HashMap<String, SweepRow> =
            rows.into_iter().map(|row| (row.id.clone(), row)).collect();
        let mut claimed = Vec::new();
        for item in due {
            let Some(row) = current.get(&item.obligation_id) else {
                continue;
            };
            if row.adapter_profile.as_deref() != Some(expected.as_str())
                || row.owner_pid != Some(owner.pid)
                || row.owner_started_at != owner.started_at
            {
                continue;
            }
            if row.updated_at != item.updated_at
                || row.last_error != item.last_error
                || row.attempts != i64::from(item.attempts)
            {
                continue;
            }
            if row.attempts >= i64::from(MAX_ATTEMPTS)
                || (now - row.created_at) > STALE_AFTER_SECONDS
            {
                transaction.execute(
                    "UPDATE delivery_ledger SET state = 'abandoned', updated_at = ?1
                     WHERE id = ?2 AND state = 'failed'
                       AND owner_pid IS ?3 AND owner_started_at IS ?4",
                    params![now, row.id, row.owner_pid, row.owner_started_at],
                )?;
                continue;
            }
            if now < item.not_before {
                continue;
            }
            let updated = transaction.execute(
                "UPDATE delivery_ledger
                 SET state = 'attempting', attempts = attempts + 1, updated_at = ?1,
                     last_error = NULL, next_attempt_at = NULL
                 WHERE id = ?2 AND state = 'failed'
                   AND owner_pid IS ?3 AND owner_started_at IS ?4",
                params![now, row.id, row.owner_pid, row.owner_started_at],
            )?;
            if updated > 0 {
                let pre_error = row.last_error.clone();
                let flood = is_flood_error(pre_error.as_deref().unwrap_or(""));
                let marker = if flood {
                    FLOOD_MARKER
                } else {
                    RECONNECTED_MARKER
                };
                let pre_error = pre_error.filter(|error| !error.is_empty());
                claimed.push(row.claimed(
                    row.attempts.max(0) as u32 + 1,
                    true,
                    Some(marker),
                    true,
                    pre_error,
                ));
            }
        }
        transaction.commit()?;
        Ok(claimed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SqliteDeliveryLedger) {
        let temporary = tempfile::tempdir().unwrap();
        let store = SqliteDeliveryLedger::open(temporary.path().to_owned());
        (temporary, store)
    }

    fn owner(pid: i64, started_at: Option<i64>) -> OwnerStamp {
        OwnerStamp { pid, started_at }
    }

    fn record_obligation(
        store: &SqliteDeliveryLedger,
        id: &str,
        platform: &str,
        profile: Option<&str>,
        owner: OwnerStamp,
        content: &str,
        now: f64,
    ) {
        store
            .record_obligation(
                &NewObligation {
                    obligation_id: id,
                    target: &format!("{platform}:42"),
                    job_id: None,
                    session_key: &format!("sk-{id}"),
                    platform,
                    chat_id: "42",
                    thread_id: None,
                    content,
                    adapter_profile: profile,
                    owner,
                },
                now,
            )
            .unwrap();
    }

    #[test]
    fn records_attempts_and_delivers() {
        let (_temporary, store) = store();
        assert!(store.record("d1", "telegram:1", None, 100.0).unwrap());
        assert!(!store.record("d1", "telegram:1", None, 101.0).unwrap());
        store.mark_attempting("d1", 102.0).unwrap();
        let row = store.get("d1").unwrap().unwrap();
        assert_eq!(row.state, DeliveryState::Attempting);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.platform.as_deref(), Some("telegram"));
        assert_eq!(row.chat_id.as_deref(), Some("1"));
        assert_eq!(row.owner_pid, Some(i64::from(std::process::id())));
        store.mark_delivered("d1", 103.0).unwrap();
        let row = store.get("d1").unwrap().unwrap();
        assert_eq!(row.state, DeliveryState::Delivered);
        assert_eq!(row.next_attempt_at, None);
    }

    #[test]
    fn failures_retry_and_abandon_at_the_cap() {
        let (_temporary, store) = store();
        store
            .record("d1", "telegram:1", Some("job"), 100.0)
            .unwrap();
        for attempt in 1..=MAX_ATTEMPTS {
            store
                .mark_attempting("d1", 100.0 + f64::from(attempt))
                .unwrap();
            store
                .mark_failed(
                    "d1",
                    "rate limited",
                    Some(200.0),
                    100.0 + f64::from(attempt),
                )
                .unwrap();
            let row = store.get("d1").unwrap().unwrap();
            assert_eq!(row.attempts, attempt);
            if attempt < MAX_ATTEMPTS {
                assert_eq!(row.state, DeliveryState::Failed);
                assert_eq!(row.next_attempt_at, Some(200.0));
            } else {
                assert_eq!(row.state, DeliveryState::Abandoned);
            }
        }
    }

    #[test]
    fn due_rows_respect_the_retry_time_and_order() {
        let (_temporary, store) = store();
        store.record("late", "telegram:1", None, 200.0).unwrap();
        store.record("early", "telegram:2", None, 100.0).unwrap();
        store.record("later", "telegram:3", None, 300.0).unwrap();
        store.mark_attempting("later", 301.0).unwrap();
        store.mark_failed("later", "x", Some(500.0), 301.0).unwrap();
        let due = store.due(400.0, 10).unwrap();
        assert_eq!(
            due.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["early", "late"]
        );
    }

    #[test]
    fn interrupted_rows_are_recovered_and_stale_rows_expire() {
        let (_temporary, store) = store();
        store.record("crashed", "telegram:1", None, 100.0).unwrap();
        store.mark_attempting("crashed", 101.0).unwrap();
        assert_eq!(store.recover_interrupted(150.0).unwrap(), 1);
        let row = store.get("crashed").unwrap().unwrap();
        assert_eq!(row.state, DeliveryState::Failed);
        assert_eq!(row.next_attempt_at, Some(150.0));

        store.record("stale", "telegram:2", None, 200.0).unwrap();
        store.prune(200.0 + STALE_AFTER_SECONDS + 1.0).unwrap();
        assert_eq!(
            store.get("stale").unwrap().unwrap().state,
            DeliveryState::Abandoned
        );
    }

    #[test]
    fn migrates_a_legacy_delivery_ledger_table() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("sessions.sqlite3");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE delivery_ledger (
                    id TEXT PRIMARY KEY NOT NULL, target TEXT NOT NULL, job_id TEXT,
                    state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                    created_at REAL NOT NULL, updated_at REAL NOT NULL,
                    last_error TEXT, next_attempt_at REAL
                );
                INSERT INTO delivery_ledger(id, target, state, created_at, updated_at)
                    VALUES ('old', 'telegram:1', 'delivered', 1.0, 2.0);",
            )
            .unwrap();
        drop(connection);
        let store = SqliteDeliveryLedger::open(temporary.path().to_owned());
        store.mark_obligation_attempting("new", 3.0).unwrap();
        let old = store.get("old").unwrap().unwrap();
        assert_eq!(old.owner_pid, None);
        assert_eq!(old.adapter_profile, None);
        store
            .record_obligation(
                &NewObligation {
                    obligation_id: "new",
                    target: "telegram:2",
                    job_id: None,
                    session_key: "sk",
                    platform: "telegram",
                    chat_id: "2",
                    thread_id: None,
                    content: "hi",
                    adapter_profile: Some(" bot "),
                    owner: owner(7, Some(9)),
                },
                3.0,
            )
            .unwrap();
        let row = store.get("new").unwrap().unwrap();
        assert_eq!(row.adapter_profile.as_deref(), Some("bot"));
        assert_eq!(row.owner_pid, Some(7));
        assert_eq!(row.owner_started_at, Some(9));
    }

    #[test]
    fn flood_policy_helpers_match_upstream() {
        assert!(is_flood_error("flood_control:12"));
        assert!(is_flood_error("Flood control exceeded. Retry in 7 seconds"));
        assert!(!is_flood_error("send_path_degraded"));
        assert!(!is_flood_error(""));
        assert_eq!(flood_wait_seconds("flood_control:12"), 12.0);
        assert_eq!(flood_wait_seconds("flood_control:junk"), 60.0);
        assert_eq!(
            flood_wait_seconds("flood control exceeded, retry in 3.5"),
            3.5
        );
        assert_eq!(flood_not_before(100.0, "flood_control:12"), 112.0);
        assert_eq!(
            flood_not_before(100.0, "flood control exceeded, retry in 3.5"),
            103.5
        );
        assert_eq!(flood_not_before(0.0, "flood_control:junk"), 60.0);
        assert_eq!(flood_retry_delay(12.0), 14.0);
        assert_eq!(flood_retry_delay(10_000.0), 902.0);
        assert_eq!(flood_retry_delay(f64::NAN), 62.0);
    }

    #[test]
    fn owners_and_failed_rows_are_read_by_exact_stamp() {
        let (_temporary, store) = store();
        let old = owner(11, Some(111));
        let me = owner(22, Some(222));
        record_obligation(&store, "o-pending", "telegram", None, old, "reply", 100.0);
        record_obligation(
            &store,
            "o-mine",
            "telegram",
            Some(" bot "),
            me,
            "reply",
            100.0,
        );
        let long_error = "x".repeat(600);
        store
            .mark_obligation_failed("o-mine", &long_error, 100.0)
            .unwrap();
        record_obligation(
            &store,
            "o-done",
            "telegram",
            None,
            owner(33, None),
            "reply",
            100.0,
        );
        store.mark_obligation_delivered("o-done", 100.0).unwrap();

        let owners = store.list_obligation_owners().unwrap();
        assert_eq!(
            owners,
            HashSet::from([
                RecordedOwner {
                    pid: Some(11),
                    started_at: Some(111)
                },
                RecordedOwner {
                    pid: Some(22),
                    started_at: Some(222)
                },
            ])
        );
        let failed = store.list_owned_failed_obligations(me).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].platform, "telegram");
        assert_eq!(failed[0].adapter_profile.as_deref(), Some("bot"));
        assert_eq!(failed[0].last_error.as_deref(), Some(&long_error[..500]));
        assert_eq!(failed[0].attempts, 0);
        assert!(
            store
                .list_owned_failed_obligations(owner(22, None))
                .unwrap()
                .is_empty()
        );
        let candidates = store
            .list_runtime_retry_candidates("telegram", Some("bot"), me)
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].obligation_id, "o-mine");
        assert_eq!(
            candidates[0].last_error.as_deref(),
            Some(&long_error[..500])
        );
        assert!(
            store
                .list_runtime_retry_candidates("telegram", None, me)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_runtime_retry_candidates("telegram", Some("bot"), owner(22, None))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn crash_left_reply_is_unowned_attempting_and_idempotent() {
        let (_temporary, store) = store();
        let old = owner(11, Some(111));
        record_obligation(&store, "o-ledgered", "telegram", None, old, "hello", 100.0);
        assert!(
            !store
                .record_crash_left_reply(&CrashLeftReply {
                    obligation_id: "o-crash-1",
                    session_key: "sk-o-ledgered",
                    platform: "telegram",
                    chat_id: "42",
                    thread_id: None,
                    content: "hello",
                    since: 99.0,
                    adapter_profile: None,
                    now: 100.0,
                })
                .unwrap()
        );
        assert!(
            store
                .record_crash_left_reply(&CrashLeftReply {
                    obligation_id: "o-crash-2",
                    session_key: "sk-new",
                    platform: "telegram",
                    chat_id: "42",
                    thread_id: Some("7"),
                    content: "hello",
                    since: 99.0,
                    adapter_profile: None,
                    now: 100.0,
                })
                .unwrap()
        );
        assert!(
            !store
                .record_crash_left_reply(&CrashLeftReply {
                    obligation_id: "o-crash-3",
                    session_key: "sk-new",
                    platform: "telegram",
                    chat_id: "42",
                    thread_id: Some("7"),
                    content: "hello",
                    since: 100.0,
                    adapter_profile: None,
                    now: 101.0,
                })
                .unwrap()
        );
        let row = store.get("o-crash-2").unwrap().unwrap();
        assert_eq!(row.state, DeliveryState::Attempting);
        assert_eq!(row.owner_pid, None);
        assert_eq!(row.thread_id.as_deref(), Some("7"));
        let dead = HashSet::from([RecordedOwner {
            pid: None,
            started_at: None,
        }]);
        let me = owner(22, Some(222));
        let claimed = store
            .sweep_recoverable_obligations(200.0, None, None, me, &dead)
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].obligation_id, "o-crash-2");
        assert_eq!(claimed[0].thread_id.as_deref(), Some("7"));
        assert_eq!(claimed[0].content, "hello");
        assert!(claimed[0].needs_marker);
    }

    #[test]
    fn release_runtime_claim_refunds_only_this_owners_attempting_row() {
        let (_temporary, store) = store();
        let me = owner(22, Some(222));
        let old = owner(11, Some(111));
        record_obligation(&store, "o-run", "telegram", None, me, "reply", 100.0);
        store.mark_obligation_attempting("o-run", 101.0).unwrap();
        assert!(
            !store
                .release_runtime_obligation_claim("o-run", "adapter gone", owner(22, None), 102.0)
                .unwrap()
        );
        assert!(
            !store
                .release_runtime_obligation_claim("o-run", "adapter gone", old, 102.0)
                .unwrap()
        );
        // The live claim spends an attempt through the runtime sweep first.
        store
            .mark_obligation_failed("o-run", "send_path_degraded", 101.0)
            .unwrap();
        let candidates = store
            .list_runtime_retry_candidates("telegram", None, me)
            .unwrap();
        let due = vec![RetryDue {
            obligation_id: "o-run".into(),
            updated_at: candidates[0].updated_at,
            last_error: candidates[0].last_error.clone(),
            attempts: candidates[0].attempts,
            not_before: 101.0,
        }];
        store
            .sweep_failed_obligations_for_runtime("telegram", 102.0, None, me, &due)
            .unwrap();
        assert!(
            store
                .release_runtime_obligation_claim("o-run", "adapter gone", me, 103.0)
                .unwrap()
        );
        let row = store.get("o-run").unwrap().unwrap();
        assert_eq!(row.state, DeliveryState::Failed);
        assert_eq!(row.attempts, 0);
        assert_eq!(row.last_error.as_deref(), Some("adapter gone"));
        assert!(
            !store
                .release_runtime_obligation_claim("o-run", "", me, 104.0)
                .unwrap()
        );
    }

    #[test]
    fn recoverable_sweep_claims_dead_owner_rows() {
        let (_temporary, store) = store();
        let old = owner(11, Some(111));
        let me = owner(22, Some(222));
        record_obligation(&store, "o-plain", "telegram", None, old, "reply", 100.0);
        record_obligation(&store, "o-failed", "telegram", None, old, "reply", 100.0);
        store
            .mark_obligation_failed("o-failed", "boom", 101.0)
            .unwrap();
        record_obligation(&store, "o-live", "telegram", None, me, "reply", 100.0);
        let dead = HashSet::from([RecordedOwner {
            pid: Some(11),
            started_at: Some(111),
        }]);
        let claimed = store
            .sweep_recoverable_obligations(110.0, None, None, me, &dead)
            .unwrap();
        assert_eq!(claimed.len(), 2);
        let plain = claimed
            .iter()
            .find(|row| row.obligation_id == "o-plain")
            .unwrap();
        assert!(!plain.needs_marker);
        assert_eq!(plain.marker, None);
        assert_eq!(plain.attempts, 1);
        assert_eq!(plain.profile, "default");
        let failed = claimed
            .iter()
            .find(|row| row.obligation_id == "o-failed")
            .unwrap();
        assert!(failed.needs_marker);
        assert_eq!(failed.marker, None);
        assert_eq!(failed.attempts, 1);
        assert_eq!(
            store.list_obligation_owners().unwrap(),
            HashSet::from([RecordedOwner {
                pid: Some(22),
                started_at: Some(222)
            }])
        );
        assert!(
            store
                .sweep_recoverable_obligations(
                    111.0,
                    None,
                    None,
                    old,
                    &HashSet::from([RecordedOwner {
                        pid: Some(11),
                        started_at: Some(111)
                    }])
                )
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recoverable_sweep_abandons_exhausted_and_filters_targets() {
        let (_temporary, store) = store();
        let old = owner(11, Some(111));
        let me = owner(22, Some(222));
        record_obligation(&store, "o-stale", "telegram", None, old, "reply", 100.0);
        let later = 100.0 + 24.0 * 3600.0 + 1.0;
        record_obligation(&store, "o-slack", "slack", None, old, "reply", later);
        record_obligation(
            &store,
            "o-bot",
            "telegram",
            Some("bot"),
            old,
            "reply",
            later,
        );
        let dead = HashSet::from([RecordedOwner {
            pid: Some(11),
            started_at: Some(111),
        }]);
        let platforms = HashSet::from(["telegram".to_owned()]);
        let targets = HashSet::from([("telegram".to_owned(), Some("default".to_owned()))]);
        let claimed = store
            .sweep_recoverable_obligations(later, Some(&platforms), Some(&targets), me, &dead)
            .unwrap();
        assert!(claimed.is_empty());
        assert!(
            store
                .list_obligation_owners()
                .unwrap()
                .contains(&RecordedOwner {
                    pid: Some(11),
                    started_at: Some(111)
                })
        );
        assert_eq!(
            store.get("o-stale").unwrap().unwrap().state,
            DeliveryState::Abandoned
        );
        let claimed = store
            .sweep_recoverable_obligations(later, None, None, me, &dead)
            .unwrap();
        let mut ids: Vec<_> = claimed
            .iter()
            .map(|row| row.obligation_id.as_str())
            .collect();
        ids.sort();
        assert_eq!(ids, vec!["o-bot", "o-slack"]);
        let bot = claimed
            .iter()
            .find(|row| row.obligation_id == "o-bot")
            .unwrap();
        assert_eq!(bot.profile, "bot");
    }

    #[test]
    fn recoverable_sweep_adopts_a_flood_row_inside_its_wait() {
        let (_temporary, store) = store();
        let old = owner(11, Some(111));
        let me = owner(22, Some(222));
        record_obligation(&store, "o-flood", "telegram", None, old, "reply", 100.0);
        store
            .mark_obligation_failed("o-flood", "flood_control:30", 100.0)
            .unwrap();
        let old_dead = HashSet::from([RecordedOwner {
            pid: Some(11),
            started_at: Some(111),
        }]);
        let adopted = store
            .sweep_recoverable_obligations(105.0, None, None, me, &old_dead)
            .unwrap();
        assert_eq!(adopted.len(), 1);
        assert!(adopted[0].adopted);
        assert_eq!(adopted[0].not_before, Some(130.0));
        assert_eq!(adopted[0].attempts, 0);
        assert!(!adopted[0].needs_marker);
        assert_eq!(
            store.list_owned_failed_obligations(me).unwrap()[0]
                .last_error
                .as_deref(),
            Some("flood_control:30")
        );
        let me_dead = HashSet::from([RecordedOwner {
            pid: Some(22),
            started_at: Some(222),
        }]);
        let claimed = store
            .sweep_recoverable_obligations(131.0, None, None, old, &me_dead)
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(!claimed[0].adopted);
        assert_eq!(claimed[0].marker.as_deref(), Some(FLOOD_MARKER));
        assert_eq!(claimed[0].attempts, 1);
        assert_eq!(store.get("o-flood").unwrap().unwrap().last_error, None);
    }

    #[test]
    fn runtime_sweep_claims_due_unchanged_rows_of_this_owner() {
        let (_temporary, store) = store();
        let me = owner(22, Some(222));
        for (id, error) in [
            ("o-due", "send_path_degraded"),
            ("o-later", "boom"),
            ("o-flood", "flood_control:5"),
            ("o-moved", "boom"),
        ] {
            record_obligation(&store, id, "telegram", None, me, "reply", 100.0);
            store.mark_obligation_failed(id, error, 100.0).unwrap();
        }
        let candidates = store
            .list_runtime_retry_candidates("telegram", None, me)
            .unwrap();
        let due: Vec<RetryDue> = candidates
            .iter()
            .map(|candidate| RetryDue {
                obligation_id: candidate.obligation_id.clone(),
                updated_at: candidate.updated_at,
                last_error: candidate.last_error.clone(),
                attempts: candidate.attempts,
                not_before: if candidate.obligation_id == "o-later" {
                    160.0
                } else {
                    100.0
                },
            })
            .collect();
        store
            .mark_obligation_failed("o-moved", "boom", 101.0)
            .unwrap();
        assert!(
            store
                .sweep_failed_obligations_for_runtime(
                    "telegram",
                    101.0,
                    None,
                    owner(22, None),
                    &due
                )
                .unwrap()
                .is_empty()
        );
        let claimed = store
            .sweep_failed_obligations_for_runtime("telegram", 101.0, None, me, &due)
            .unwrap();
        let claimed: HashMap<_, _> = claimed
            .into_iter()
            .map(|row| (row.obligation_id.clone(), row))
            .collect();
        assert_eq!(
            claimed.keys().cloned().collect::<HashSet<_>>(),
            HashSet::from(["o-due".to_owned(), "o-flood".to_owned()])
        );
        let due_row = &claimed["o-due"];
        assert_eq!(due_row.marker.as_deref(), Some(RECONNECTED_MARKER));
        assert!(due_row.runtime_recovery);
        assert_eq!(due_row.last_error.as_deref(), Some("send_path_degraded"));
        assert_eq!(due_row.attempts, 1);
        assert_eq!(claimed["o-flood"].marker.as_deref(), Some(FLOOD_MARKER));
        let errors: HashSet<_> = store
            .list_owned_failed_obligations(me)
            .unwrap()
            .into_iter()
            .filter_map(|row| row.last_error)
            .collect();
        assert_eq!(errors, HashSet::from(["boom".to_owned()]));
    }

    #[test]
    fn runtime_sweep_is_scoped_and_respects_cap_and_deadline() {
        let (temporary, store) = store();
        let me = owner(22, Some(222));
        record_obligation(&store, "mine", "telegram", None, me, "reply", 100.0);
        store
            .mark_obligation_failed("mine", "send_path_degraded", 100.0)
            .unwrap();
        record_obligation(
            &store,
            "other",
            "telegram",
            Some("reviewer"),
            me,
            "reply",
            100.0,
        );
        store
            .mark_obligation_failed("other", "send_path_degraded", 100.0)
            .unwrap();
        record_obligation(&store, "slack", "slack", None, me, "reply", 100.0);
        store
            .mark_obligation_failed("slack", "send_path_degraded", 100.0)
            .unwrap();
        let due_one = |id: &str, not_before: f64| RetryDue {
            obligation_id: id.to_owned(),
            updated_at: 100.0,
            last_error: Some("send_path_degraded".to_owned()),
            attempts: 0,
            not_before,
        };
        // Profile scope: default sweep must not claim the reviewer identity's row.
        let claimed = store
            .sweep_failed_obligations_for_runtime(
                "telegram",
                105.0,
                Some("reviewer"),
                me,
                &[due_one("other", 100.0)],
            )
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].profile, "reviewer");

        // Not yet due is left failed.
        let not_due = store
            .sweep_failed_obligations_for_runtime(
                "telegram",
                105.0,
                None,
                me,
                &[due_one("mine", 200.0)],
            )
            .unwrap();
        assert!(not_due.is_empty());
        assert_eq!(
            store.get("mine").unwrap().unwrap().state,
            DeliveryState::Failed
        );

        // Another owner (or an unknown start stamp) cannot claim this process's rows.
        assert!(
            store
                .sweep_failed_obligations_for_runtime(
                    "telegram",
                    105.0,
                    None,
                    old_owner(),
                    &[due_one("mine", 100.0)],
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .sweep_failed_obligations_for_runtime(
                    "telegram",
                    105.0,
                    None,
                    owner(22, None),
                    &[due_one("mine", 100.0)],
                )
                .unwrap()
                .is_empty()
        );

        // Exhausted and stale candidates are abandoned, not claimed.
        record_obligation(&store, "capped", "telegram", None, me, "reply", 100.0);
        store
            .mark_obligation_failed("capped", "boom", 100.0)
            .unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE delivery_ledger SET attempts = ?1 WHERE id = 'capped'",
                [i64::from(MAX_ATTEMPTS)],
            )
            .unwrap();
        drop(connection);
        let abandons = store
            .sweep_failed_obligations_for_runtime(
                "telegram",
                500.0,
                None,
                me,
                &[RetryDue {
                    obligation_id: "capped".to_owned(),
                    updated_at: 100.0,
                    last_error: Some("boom".to_owned()),
                    attempts: MAX_ATTEMPTS,
                    not_before: 0.0,
                }],
            )
            .unwrap();
        assert!(abandons.is_empty());
        assert_eq!(
            store.get("capped").unwrap().unwrap().state,
            DeliveryState::Abandoned
        );
        record_obligation(&store, "old", "telegram", None, me, "reply", 100.0);
        store.mark_obligation_failed("old", "boom", 100.0).unwrap();
        let abandons = store
            .sweep_failed_obligations_for_runtime(
                "telegram",
                100.0 + STALE_AFTER_SECONDS + 1.0,
                None,
                me,
                &[RetryDue {
                    obligation_id: "old".to_owned(),
                    updated_at: 100.0,
                    last_error: Some("boom".to_owned()),
                    attempts: 0,
                    not_before: 0.0,
                }],
            )
            .unwrap();
        assert!(abandons.is_empty());
        assert_eq!(
            store.get("old").unwrap().unwrap().state,
            DeliveryState::Abandoned
        );
        // A stream of failed rows for another platform is untouched.
        assert_eq!(
            store.get("slack").unwrap().unwrap().state,
            DeliveryState::Failed
        );
    }

    fn old_owner() -> OwnerStamp {
        owner(11, Some(111))
    }
}
