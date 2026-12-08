//! Durable, explicit claims only; this module never dispatches cron jobs.
use std::{fs, io, path::PathBuf};

use hermes_runtime::AdapterError;
use rusqlite::{OptionalExtension, params};

use crate::connect;

/// A persisted claim. The opaque token fences releases by earlier owners.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronClaim {
    pub job_id: String,
    pub occurrence: String,
    pub token: String,
}

/// Terminal outcome of an explicitly claimed occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CronOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// Profile-scoped claim storage. A claim remains until explicitly released,
/// including across process termination; it never expires automatically.
#[derive(Clone)]
pub struct SqliteCronClaims {
    db_path: PathBuf,
}

impl SqliteCronClaims {
    pub async fn open(root: PathBuf) -> Result<Self, AdapterError> {
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(&root)?;
            let db_path = root.canonicalize()?.join("sessions.sqlite3");
            connect(&db_path)?.execute_batch(
                "CREATE TABLE IF NOT EXISTS cron_claims (
                    job_id TEXT PRIMARY KEY NOT NULL CHECK(length(job_id) > 0),
                    occurrence TEXT NOT NULL CHECK(length(occurrence) > 0),
                    token TEXT NOT NULL CHECK(length(token) > 0)
                );
                CREATE TABLE IF NOT EXISTS cron_outcomes (
                    job_id TEXT NOT NULL,
                    occurrence TEXT NOT NULL,
                    outcome TEXT NOT NULL CHECK(outcome IN ('succeeded', 'failed', 'cancelled')),
                    PRIMARY KEY(job_id, occurrence)
                );
                CREATE TABLE IF NOT EXISTS cron_cancellations (
                    job_id TEXT NOT NULL,
                    occurrence TEXT NOT NULL,
                    reason TEXT,
                    cancelled_at INTEGER NOT NULL,
                    PRIMARY KEY(job_id, occurrence)
                );
                CREATE TABLE IF NOT EXISTS cron_incidents (
                    id TEXT PRIMARY KEY NOT NULL,
                    job_id TEXT NOT NULL,
                    occurrence TEXT NOT NULL,
                    state TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    acked_at INTEGER
                );",
            )?;
            let connection = connect(&db_path)?;
            let has_time = connection
                .prepare("PRAGMA table_info(cron_claims)")?
                .query_map([], |row| row.get::<_, String>(1))?
                .any(|name| name.is_ok_and(|name| name == "claimed_at"));
            if !has_time {
                // Nullable: claims made before this column existed are never auto-recovered.
                connection.execute("ALTER TABLE cron_claims ADD COLUMN claimed_at INTEGER", [])?;
            }
            Ok(Self { db_path })
        })
        .await?
    }

    /// Atomically claim a job, returning None if any occurrence is already claimed.
    /// The caller defines and normalizes occurrence identifiers and checks eligibility.
    pub async fn try_claim(
        &self,
        job_id: &str,
        occurrence: &str,
    ) -> Result<Option<CronClaim>, AdapterError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        self.try_claim_at(job_id, occurrence, now).await
    }

    /// Like `try_claim`, stamping the claim with a caller-supplied clock (epoch seconds).
    pub async fn try_claim_at(
        &self,
        job_id: &str,
        occurrence: &str,
        claimed_at: i64,
    ) -> Result<Option<CronClaim>, AdapterError> {
        if job_id.is_empty() || occurrence.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "job ID and occurrence must be nonempty",
            )
            .into());
        }
        let claim = CronClaim {
            job_id: job_id.into(),
            occurrence: occurrence.into(),
            token: uuid::Uuid::new_v4().to_string(),
        };
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let inserted = connect(&path)?.execute(
                "INSERT INTO cron_claims(job_id, occurrence, token, claimed_at)
                 SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (
                     SELECT 1 FROM cron_outcomes WHERE job_id = ?1 AND occurrence = ?2
                 ) ON CONFLICT(job_id) DO NOTHING",
                params![claim.job_id, claim.occurrence, claim.token, claimed_at],
            )?;
            Ok((inserted == 1).then_some(claim))
        })
        .await?
    }

    /// Inspect the durable claim for recovery after a restart.
    pub async fn get(&self, job_id: &str) -> Result<Option<CronClaim>, AdapterError> {
        let path = self.db_path.clone();
        let job_id = job_id.to_owned();
        tokio::task::spawn_blocking(move || {
            Ok(connect(&path)?
                .query_row(
                    "SELECT job_id, occurrence, token FROM cron_claims WHERE job_id = ?1",
                    [job_id],
                    |row| {
                        Ok(CronClaim {
                            job_id: row.get(0)?,
                            occurrence: row.get(1)?,
                            token: row.get(2)?,
                        })
                    },
                )
                .optional()?)
        })
        .await?
    }

    /// Epoch-second timestamp of the current claim, if it was recorded.
    pub async fn claimed_at(&self, job_id: &str) -> Result<Option<i64>, AdapterError> {
        let path = self.db_path.clone();
        let job_id = job_id.to_owned();
        tokio::task::spawn_blocking(move || {
            Ok(connect(&path)?
                .query_row(
                    "SELECT claimed_at FROM cron_claims WHERE job_id = ?1",
                    [job_id],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten())
        })
        .await?
    }

    /// Release only the exact claim observed by the caller. Returns false when stale.
    /// Release is not proof of completion and does not record an occurrence ledger.
    pub async fn release(&self, claim: &CronClaim) -> Result<bool, AdapterError> {
        let path = self.db_path.clone();
        let claim = claim.clone();
        tokio::task::spawn_blocking(move || {
            Ok(connect(&path)?.execute(
                "DELETE FROM cron_claims WHERE job_id = ?1 AND occurrence = ?2 AND token = ?3",
                params![claim.job_id, claim.occurrence, claim.token],
            )? == 1)
        })
        .await?
    }
    /// Atomically record a terminal outcome and release the exact claim. A stale
    /// claim returns false and cannot alter the current owner or any outcome.
    /// Both success and failure fence automatic replay of this occurrence.
    pub async fn finish(
        &self,
        claim: &CronClaim,
        outcome: CronOutcome,
    ) -> Result<bool, AdapterError> {
        let path = self.db_path.clone();
        let claim = claim.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = connect(&path)?;
            let transaction = connection.transaction()?;
            let removed = transaction.execute(
                "DELETE FROM cron_claims WHERE job_id = ?1 AND occurrence = ?2 AND token = ?3",
                params![claim.job_id, claim.occurrence, claim.token],
            )?;
            if removed == 1 {
                let value = match outcome {
                    CronOutcome::Succeeded => "succeeded",
                    CronOutcome::Failed => "failed",
                    CronOutcome::Cancelled => "cancelled",
                };
                transaction.execute(
                    "INSERT INTO cron_outcomes(job_id, occurrence, outcome) VALUES (?1, ?2, ?3)",
                    params![claim.job_id, claim.occurrence, value],
                )?;
                if outcome == CronOutcome::Failed {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_secs() as i64);
                    transaction.execute(
                        "INSERT INTO cron_incidents(id, job_id, occurrence, state, created_at) \
                         VALUES (?1, ?2, ?3, 'detected', ?4) ON CONFLICT(id) DO NOTHING",
                        params![
                            format!("{}:{}", claim.job_id, claim.occurrence),
                            claim.job_id,
                            claim.occurrence,
                            now
                        ],
                    )?;
                }
            }
            transaction.commit()?;
            Ok(removed == 1)
        })
        .await?
    }

    /// Release one job's outstanding claim and record a cancellation.
    pub async fn cancel(
        &self,
        job_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<CronClaim>, AdapterError> {
        let path = self.db_path.clone();
        let job_id = job_id.to_owned();
        let reason = reason.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let mut connection = connect(&path)?;
            let transaction = connection.transaction()?;
            let claim = transaction
                .query_row(
                    "SELECT occurrence, token FROM cron_claims WHERE job_id = ?1",
                    [job_id.as_str()],
                    |row| {
                        Ok(CronClaim {
                            job_id: job_id.clone(),
                            occurrence: row.get(0)?,
                            token: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            let Some(claim) = claim else {
                transaction.commit()?;
                return Ok(None);
            };
            let removed = transaction.execute(
                "DELETE FROM cron_claims WHERE job_id = ?1 AND occurrence = ?2 AND token = ?3",
                params![job_id, claim.occurrence, claim.token],
            )?;
            if removed != 1 {
                transaction.commit()?;
                return Ok(None);
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs() as i64);
            transaction.execute(
                "INSERT INTO cron_outcomes(job_id, occurrence, outcome) VALUES (?1, ?2, 'cancelled') \
                 ON CONFLICT(job_id, occurrence) DO UPDATE SET outcome = 'cancelled'",
                params![job_id, claim.occurrence],
            )?;
            transaction.execute(
                "INSERT INTO cron_cancellations(job_id, occurrence, reason, cancelled_at) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(job_id, occurrence) DO UPDATE SET reason = excluded.reason, \
                 cancelled_at = excluded.cancelled_at",
                params![job_id, claim.occurrence, reason, now],
            )?;
            transaction.commit()?;
            Ok(Some(claim))
        })
        .await?
    }

    /// Inspect a terminal occurrence without changing its replay fence.
    pub async fn outcome(
        &self,
        job_id: &str,
        occurrence: &str,
    ) -> Result<Option<CronOutcome>, AdapterError> {
        let path = self.db_path.clone();
        let job_id = job_id.to_owned();
        let occurrence = occurrence.to_owned();
        tokio::task::spawn_blocking(move || {
            let value: Option<String> = connect(&path)?
                .query_row(
                    "SELECT outcome FROM cron_outcomes WHERE job_id = ?1 AND occurrence = ?2",
                    params![job_id, occurrence],
                    |row| row.get(0),
                )
                .optional()?;
            match value.as_deref() {
                None => Ok(None),
                Some("succeeded") => Ok(Some(CronOutcome::Succeeded)),
                Some("failed") => Ok(Some(CronOutcome::Failed)),
                Some("cancelled") => Ok(Some(CronOutcome::Cancelled)),
                Some(_) => {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "invalid cron outcome").into())
                }
            }
        })
        .await?
    }
}
