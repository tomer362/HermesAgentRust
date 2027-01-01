//! Durable Kanban dispatcher primitives: atomic claims, stale/orphan claim recovery,
//! failure accounting and worker-spawn bookkeeping. Orchestration lives in the gateway/CLI.

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::kanban::{
    DEFAULT_CLAIM_TTL_SECONDS, KanbanActor, KanbanError, KanbanResult, KanbanStore, Run, Task,
    append_event, now_secs, validate_board_slug,
};

type ClaimRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);
type OrphanRow = (String, Option<String>, Option<i64>, Option<i64>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnFailureRecord {
    pub task_id: String,
    pub failures: i64,
    pub retry_status: String,
    pub auto_blocked: bool,
}

/// One running task row read by the dispatcher supervision loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningWorker {
    pub task_id: String,
    pub assignee: String,
    pub worker_pid: Option<i64>,
    pub worker_started_at: Option<i64>,
    pub claim_lock: Option<String>,
    pub claim_expires: Option<i64>,
    pub active_started_at: Option<i64>,
    pub max_runtime_seconds: Option<i64>,
    pub last_heartbeat_at: Option<i64>,
    pub current_run_id: Option<i64>,
}

/// Outcome of one supervised reclaim (crash/timeout) with failure accounting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimRecord {
    pub task_id: String,
    pub retry_status: String,
    pub failures: i64,
    pub auto_blocked: bool,
}

/// Options for one supervised reclaim (crash, protocol violation, rate-limit
/// requeue or terminal provider failure).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReclaimOptions {
    pub count_failure: bool,
    pub force_block: bool,
    pub stamp_error: bool,
}

impl KanbanStore {
    pub fn count_running_tasks(&self, board: &str) -> KanbanResult<usize> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE board = ?1 AND status = 'running'",
            [board],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Running tasks across every board in this store (host-level cap accounting).
    pub fn count_running_tasks_all_boards(&self) -> KanbanResult<usize> {
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE status = 'running'",
            [],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Task lookup that does not depend on the caller naming its board (notifier titles).
    pub fn task_for_notify(&self, task_id: &str) -> KanbanResult<Option<Task>> {
        let connection = self.connection()?;
        Ok(connection
            .query_row(
                "SELECT * FROM tasks WHERE id = ?1",
                [task_id],
                Self::task_from_row,
            )
            .optional()?)
    }

    /// Trailing run of clean-exit protocol violations (rate-limited runs neutral,
    /// any other closed run breaks the streak). Matches upstream
    /// `_protocol_violation_streak`: durable `protocol_violation` metadata marker
    /// with error-text fallback for legacy runs.
    pub fn protocol_violation_streak(&self, board: &str, task_id: &str) -> KanbanResult<i64> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT outcome, error, metadata FROM task_runs WHERE board = ?1 AND task_id = ?2 \
             AND ended_at IS NOT NULL ORDER BY id DESC LIMIT 50",
        )?;
        let rows = statement.query_map(params![board, task_id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut streak = 0i64;
        for row in rows {
            let (outcome, error, metadata) = row?;
            let outcome = outcome.unwrap_or_default();
            if outcome == "rate_limited" {
                continue;
            }
            let error = error.unwrap_or_default();
            let head = error
                .split(" Worker's last output: ")
                .next()
                .unwrap_or_default();
            let marked = metadata
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|value| value.get("protocol_violation").and_then(Value::as_bool))
                .unwrap_or(false);
            if outcome == "crashed" && (marked || head.contains("protocol violation")) {
                streak += 1;
                continue;
            }
            break;
        }
        Ok(streak)
    }

    /// Stamp `last_failure_error` without touching `consecutive_failures` (used for
    /// rate-limit requeues and below-budget protocol violations).
    pub fn stamp_last_failure_error(
        &self,
        board: &str,
        task_id: &str,
        error: &str,
    ) -> KanbanResult<()> {
        let board = validate_board_slug(board)?;
        let error = error.chars().take(500).collect::<String>();
        let connection = self.transaction()?;
        connection.execute(
            "UPDATE tasks SET last_failure_error = ?1 WHERE board = ?2 AND id = ?3",
            params![error, board, task_id],
        )?;
        Ok(())
    }

    pub fn list_dispatch_candidates(
        &self,
        board: &str,
        status: &str,
        limit: Option<usize>,
    ) -> KanbanResult<Vec<Task>> {
        let board = validate_board_slug(board)?;
        if !matches!(status, "ready" | "review") {
            return Err(KanbanError::Invalid(
                "dispatch candidates status must be ready or review".to_owned(),
            ));
        }
        let connection = self.connection()?;
        let sql = format!(
            "SELECT * FROM tasks WHERE board = ?1 AND status = ?2 AND claim_lock IS NULL \
             ORDER BY priority DESC, created_at ASC, id ASC{}",
            limit
                .map(|value| format!(" LIMIT {}", value.min(10_000)))
                .unwrap_or_default()
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params![board, status], Self::task_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Claim one task using a caller-supplied fake-clock timestamp (epoch seconds).
    pub fn claim_task_at(
        &self,
        board: &str,
        task_id: &str,
        profile: &str,
        claim_lock: &str,
        ttl_seconds: Option<i64>,
        now: i64,
    ) -> KanbanResult<Run> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        let unsatisfied: bool = {
            let mut statement = transaction.prepare(
                "SELECT t.id FROM task_links l JOIN tasks t ON t.board = l.board AND t.id = l.parent_id \
                 WHERE l.board = ?1 AND l.child_id = ?2 AND t.status NOT IN ('done', 'archived') LIMIT 1",
            )?;
            let mut rows = statement.query(params![board, task_id])?;
            rows.next()?.is_some()
        };
        if unsatisfied && matches!(task.status.as_str(), "ready" | "review") {
            if task.status == "ready" {
                transaction.execute(
                    "UPDATE tasks SET status = 'todo' WHERE board = ?1 AND id = ?2 AND status = 'ready'",
                    params![board, task_id],
                )?;
                append_event(
                    &transaction,
                    &board,
                    task_id,
                    None,
                    "claim_rejected",
                    Some(json!({"reason": "parents_not_done"})),
                )?;
            } else if task.claim_lock.is_none() {
                transaction.execute(
                    "UPDATE tasks SET status = 'todo' WHERE board = ?1 AND id = ?2 AND status = 'review' AND claim_lock IS NULL",
                    params![board, task_id],
                )?;
                append_event(
                    &transaction,
                    &board,
                    task_id,
                    None,
                    "dependency_wait",
                    Some(json!({"reason": "parent_reopened", "source_status": "review"})),
                )?;
            }
            transaction.commit()?;
            return Err(KanbanError::Conflict(format!(
                "could not claim {task_id}: parent dependencies are not satisfied"
            )));
        }
        if !matches!(task.status.as_str(), "ready" | "review") {
            return Err(KanbanError::Conflict(format!(
                "could not claim {task_id}: status is {} (must be ready or review)",
                task.status
            )));
        }
        if task.claim_lock.is_some() {
            return Err(KanbanError::Conflict(format!(
                "could not claim {task_id}: already claimed"
            )));
        }
        let source_status = task.status.clone();
        let ttl = ttl_seconds.unwrap_or(DEFAULT_CLAIM_TTL_SECONDS).max(1);
        let expires = now.saturating_add(ttl);
        transaction.execute(
            "INSERT INTO task_runs(board, task_id, profile, status, started_at, claim_lock, claim_expires) \
             VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6)",
            params![board, task_id, profile, now, claim_lock, expires],
        )?;
        let run_id = transaction.last_insert_rowid();
        transaction.execute(
            "UPDATE tasks SET status = 'running', assignee = ?1, started_at = COALESCE(started_at, ?2), \
             current_run_id = ?3, claim_lock = ?4, claim_expires = ?5, worker_pid = NULL \
             WHERE board = ?6 AND id = ?7",
            params![profile, now, run_id, claim_lock, expires, board, task_id],
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            Some(run_id),
            "claimed",
            Some(json!({
                "profile": profile,
                "source_status": source_status,
                "claim_lock": claim_lock,
                "claim_expires": expires,
            })),
        )?;
        let run = transaction.query_row(
            "SELECT * FROM task_runs WHERE id = ?1",
            [run_id],
            Self::run_from_row,
        )?;
        transaction.commit()?;
        Ok(run)
    }

    /// Atomically pick and claim the next unclaimed ready task (or review task when
    /// `include_review` is set), in dispatcher order (priority DESC, created_at ASC).
    pub fn claim_next_task_at(
        &self,
        board: &str,
        profile: &str,
        claim_lock: &str,
        ttl_seconds: Option<i64>,
        now: i64,
        include_review: bool,
    ) -> KanbanResult<Option<(Task, Run)>> {
        let board = validate_board_slug(board)?;
        let mut statuses = vec!["ready"];
        if include_review {
            statuses.push("review");
        }
        for status in statuses {
            for candidate in self.list_dispatch_candidates(&board, status, Some(50))? {
                match self.claim_task_at(
                    &board,
                    &candidate.id,
                    profile,
                    claim_lock,
                    ttl_seconds,
                    now,
                ) {
                    Ok(run) => {
                        let task =
                            Self::get_task_in_board(&self.connection()?, &board, &candidate.id)?;
                        return Ok(Some((task, run)));
                    }
                    Err(KanbanError::Conflict(_)) | Err(KanbanError::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(None)
    }

    fn claimed_source_status(
        transaction: &rusqlite::Transaction<'_>,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
    ) -> KanbanResult<Option<String>> {
        let Some(run_id) = run_id else {
            return Ok(None);
        };
        let payload: Option<String> = transaction
            .query_row(
                "SELECT payload FROM task_events WHERE board = ?1 AND task_id = ?2 \
                 AND run_id = ?3 AND kind = 'claimed' ORDER BY id DESC LIMIT 1",
                params![board, task_id, run_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(payload
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|payload| {
                payload
                    .get("source_status")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }))
    }

    /// Reclaim running tasks whose claim TTL expired at `now`; returns reclaimed task ids.
    /// Honors a failure limit like upstream `release_stale_claims`, auto-blocking with
    /// `gave_up` once consecutive failures reach the limit.
    pub fn recover_stale_claims_at(
        &self,
        board: &str,
        now: i64,
        failure_limit: i64,
    ) -> KanbanResult<Vec<String>> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<ClaimRow> = {
            let mut statement = transaction.prepare(
                "SELECT id, claim_lock, claim_expires, current_run_id, consecutive_failures \
                 FROM tasks WHERE board = ?1 AND status = 'running' AND claim_lock IS NOT NULL \
                 AND claim_expires IS NOT NULL AND claim_expires <= ?2 ORDER BY id",
            )?;
            let mapped = statement.query_map(params![board, now], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let mut reclaimed = Vec::new();
        for (task_id, claim_lock, claim_expires, run_id, failures) in rows {
            let retry_status = Self::claimed_source_status(&transaction, &board, &task_id, run_id)?
                .filter(|status| matches!(status.as_str(), "ready" | "review"))
                .unwrap_or_else(|| "ready".to_owned());
            let changed = transaction.execute(
                "UPDATE tasks SET status = ?1, claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, current_run_id = NULL \
                 WHERE board = ?2 AND id = ?3 AND status = 'running' \
                 AND claim_lock IS ?4 AND claim_expires IS ?5",
                params![retry_status, board, task_id, claim_lock, claim_expires],
            )?;
            if changed != 1 {
                continue;
            }
            let error = format!("claim expired without a completion (now={now})");
            Self::end_run(
                &transaction,
                &board,
                &task_id,
                run_id,
                "reclaimed",
                "reclaimed",
                Some(&error),
                Some(&json!({
                    "stale_lock": claim_lock,
                    "claim_expires": claim_expires,
                    "now": now,
                    "retry_status": retry_status,
                })),
                Some("dispatcher"),
                now,
            )?;
            append_event(
                &transaction,
                &board,
                &task_id,
                run_id,
                "reclaimed",
                Some(json!({
                    "stale_lock": claim_lock,
                    "claim_expires": claim_expires,
                    "now": now,
                    "retry_status": retry_status,
                    "error": error,
                })),
            )?;
            let new_failures = failures.unwrap_or(0).saturating_add(1);
            let limit = failure_limit.max(1);
            if new_failures >= limit {
                transaction.execute(
                    "UPDATE tasks SET status = 'blocked', consecutive_failures = ?1, \
                     last_failure_error = ?2 WHERE board = ?3 AND id = ?4",
                    params![new_failures, error, board, task_id],
                )?;
                append_event(
                    &transaction,
                    &board,
                    &task_id,
                    run_id,
                    "gave_up",
                    Some(json!({
                        "failures": new_failures,
                        "effective_limit": limit,
                        "error": error,
                        "trigger_outcome": "reclaimed",
                        "retry_status": retry_status,
                    })),
                )?;
            } else {
                transaction.execute(
                    "UPDATE tasks SET consecutive_failures = ?1, last_failure_error = ?2 \
                     WHERE board = ?3 AND id = ?4",
                    params![new_failures, error, board, task_id],
                )?;
            }
            reclaimed.push(task_id);
        }
        transaction.commit()?;
        Ok(reclaimed)
    }

    /// Reclaim running tasks with no heartbeat for `stale_timeout_seconds` (0 disables).
    /// Does not count against the retry breaker (matches upstream `detect_stale_running`).
    pub fn detect_stale_running_at(
        &self,
        board: &str,
        now: i64,
        stale_timeout_seconds: i64,
    ) -> KanbanResult<Vec<String>> {
        if stale_timeout_seconds <= 0 {
            return Ok(Vec::new());
        }
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<ClaimRow> = {
            let mut statement = transaction.prepare(
                "SELECT t.id, t.claim_lock, t.current_run_id, t.last_heartbeat_at, \
                 COALESCE(r.started_at, t.started_at) \
                 FROM tasks t LEFT JOIN task_runs r ON r.id = t.current_run_id \
                 WHERE t.board = ?1 AND t.status = 'running' ORDER BY t.id",
            )?;
            let mapped = statement.query_map([&board], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let mut stale = Vec::new();
        for (task_id, claim_lock, run_id, last_heartbeat, started_at) in rows {
            let Some(started_at) = started_at else {
                continue;
            };
            let elapsed = now.saturating_sub(started_at);
            if elapsed < stale_timeout_seconds {
                continue;
            }
            if let Some(heartbeat) = last_heartbeat
                && now.saturating_sub(heartbeat) < 3600
            {
                continue;
            }
            let retry_status = Self::claimed_source_status(&transaction, &board, &task_id, run_id)?
                .filter(|status| matches!(status.as_str(), "ready" | "review"))
                .unwrap_or_else(|| "ready".to_owned());
            let changed = transaction.execute(
                "UPDATE tasks SET status = ?1, claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, current_run_id = NULL \
                 WHERE board = ?2 AND id = ?3 AND status = 'running' AND claim_lock IS ?4",
                params![retry_status, board, task_id, claim_lock],
            )?;
            if changed != 1 {
                continue;
            }
            let error = if let Some(heartbeat) = last_heartbeat {
                format!(
                    "no heartbeat for {}s after {}s running",
                    now.saturating_sub(heartbeat),
                    elapsed
                )
            } else {
                format!("no heartbeat ever after {elapsed}s running")
            };
            Self::end_run(
                &transaction,
                &board,
                &task_id,
                run_id,
                "stale",
                "stale",
                Some(&error),
                Some(&json!({
                    "elapsed_seconds": elapsed,
                    "last_heartbeat_at": last_heartbeat,
                    "timeout_seconds": stale_timeout_seconds,
                    "retry_status": retry_status,
                    "now": now,
                })),
                Some("dispatcher"),
                now,
            )?;
            append_event(
                &transaction,
                &board,
                &task_id,
                run_id,
                "stale",
                Some(json!({
                    "elapsed_seconds": elapsed,
                    "last_heartbeat_at": last_heartbeat,
                    "timeout_seconds": stale_timeout_seconds,
                    "retry_status": retry_status,
                    "error": error,
                })),
            )?;
            stale.push(task_id);
        }
        transaction.commit()?;
        Ok(stale)
    }

    /// Requeue running cards with broken claim bookkeeping (no claim_lock/expires).
    pub fn reconcile_orphaned_running_at(
        &self,
        board: &str,
        now: i64,
    ) -> KanbanResult<Vec<String>> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<OrphanRow> = {
            let mut statement = transaction.prepare(
                "SELECT id, claim_lock, claim_expires, current_run_id FROM tasks \
                 WHERE board = ?1 AND status = 'running' \
                 AND (claim_lock IS NULL OR claim_expires IS NULL) ORDER BY id",
            )?;
            let mapped = statement.query_map([&board], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };
        let mut reconciled = Vec::new();
        for (task_id, claim_lock, claim_expires, run_id) in rows {
            let changed = transaction.execute(
                "UPDATE tasks SET status = 'ready', claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, current_run_id = NULL \
                 WHERE board = ?1 AND id = ?2 AND status = 'running' \
                 AND claim_lock IS ?3 AND claim_expires IS ?4",
                params![board, task_id, claim_lock, claim_expires],
            )?;
            if changed != 1 {
                continue;
            }
            let payload = json!({
                "reason": "orphaned_running",
                "claim_lock": claim_lock,
                "claim_expires": claim_expires,
                "now": now,
            });
            Self::end_run(
                &transaction,
                &board,
                &task_id,
                run_id,
                "reclaimed",
                "reclaimed",
                Some("orphaned running card (broken claim bookkeeping)"),
                Some(&payload),
                Some("dispatcher"),
                now,
            )?;
            transaction.execute(
                "INSERT INTO task_comments(board, task_id, author, body, created_at) \
                 VALUES (?1, ?2, 'dispatcher', \
                 'reconciliation: card was running with no valid claim — requeued to ready', ?3)",
                params![board, task_id, now],
            )?;
            append_event(
                &transaction,
                &board,
                &task_id,
                run_id,
                "reconciled",
                Some(payload),
            )?;
            reconciled.push(task_id);
        }
        transaction.commit()?;
        Ok(reconciled)
    }

    /// Persist the workspace chosen for a claimed task.
    pub fn set_workspace_path(&self, board: &str, task_id: &str, path: &str) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.execute(
            "UPDATE tasks SET workspace_path = ?1 WHERE board = ?2 AND id = ?3",
            params![path, board, task_id],
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            "workspace_resolved",
            Some(json!({
                "workspace_kind": task.workspace_kind,
                "workspace_path": path,
            })),
        )?;
        let updated = Self::get_task_in_board(&transaction, &board, task_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    /// Apply `kanban.default_assignee` to an unassigned ready card before spawning.
    pub fn assign_default_assignee(
        &self,
        board: &str,
        task_id: &str,
        assignee: &str,
        now: i64,
    ) -> KanbanResult<bool> {
        let board = validate_board_slug(board)?;
        let assignee = assignee.trim();
        if assignee.is_empty() {
            return Ok(false);
        }
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE tasks SET assignee = ?1 WHERE board = ?2 AND id = ?3 \
             AND status = 'ready' AND claim_lock IS NULL AND trim(assignee) = ''",
            params![assignee, board, task_id],
        )?;
        if changed == 1 {
            append_event(
                &transaction,
                &board,
                task_id,
                None,
                "default_assigned",
                Some(json!({"assignee": assignee, "now": now})),
            )?;
        }
        transaction.commit()?;
        Ok(changed == 1)
    }

    /// Record an accepted worker spawn: durable pid + `spawned` event.
    pub fn record_worker_spawned(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        pid: Option<i64>,
        workspace_path: &str,
        now: i64,
    ) -> KanbanResult<()> {
        self.record_worker_spawned_with_identity(
            board,
            task_id,
            run_id,
            pid,
            None,
            workspace_path,
            now,
        )
    }

    /// Record an accepted spawn with the PID start-time fingerprint captured by the
    /// supervision probe.
    #[allow(clippy::too_many_arguments)]
    pub fn record_worker_spawned_with_identity(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        pid: Option<i64>,
        worker_started_at: Option<i64>,
        workspace_path: &str,
        now: i64,
    ) -> KanbanResult<()> {
        let board = validate_board_slug(board)?;
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "UPDATE tasks SET worker_pid = ?1, worker_started_at = ?2 WHERE board = ?3 AND id = ?4",
            params![pid, worker_started_at, board, task_id],
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "spawned",
            Some(json!({
                "worker_pid": pid,
                "worker_started_at": worker_started_at,
                "workspace_path": workspace_path,
                "now": now,
            })),
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Running tasks plus the active run metadata read by the dispatcher supervision loop.
    pub fn running_workers_for_supervision(&self, board: &str) -> KanbanResult<Vec<RunningWorker>> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT t.id, t.assignee, t.worker_pid, t.worker_started_at, t.claim_lock, \
             t.claim_expires, COALESCE(r.started_at, t.started_at), t.max_runtime_seconds, \
             t.last_heartbeat_at, t.current_run_id \
             FROM tasks t LEFT JOIN task_runs r ON r.id = t.current_run_id \
             WHERE t.board = ?1 AND t.status = 'running' ORDER BY t.id",
        )?;
        let rows = statement.query_map([&board], |row| {
            Ok(RunningWorker {
                task_id: row.get(0)?,
                assignee: row.get(1)?,
                worker_pid: row.get(2)?,
                worker_started_at: row.get(3)?,
                claim_lock: row.get(4)?,
                claim_expires: row.get(5)?,
                active_started_at: row.get(6)?,
                max_runtime_seconds: row.get(7)?,
                last_heartbeat_at: row.get(8)?,
                current_run_id: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Extend a live worker's claim expiry (task + active run) and record a
    /// `claim_extended` event. CAS-guarded on running status, pid and lock id.
    #[allow(clippy::too_many_arguments)]
    pub fn extend_worker_claim_at(
        &self,
        board: &str,
        task_id: &str,
        worker_pid: i64,
        claim_lock: &str,
        now: i64,
        ttl_seconds: i64,
        run_id: Option<i64>,
    ) -> KanbanResult<bool> {
        let board = validate_board_slug(board)?;
        let expires = now.saturating_add(ttl_seconds.max(1));
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE tasks SET claim_expires = MAX(COALESCE(claim_expires, 0), ?1) \
             WHERE board = ?2 AND id = ?3 AND status = 'running' \
             AND worker_pid = ?4 AND claim_lock = ?5",
            params![expires, board, task_id, worker_pid, claim_lock],
        )?;
        if changed != 1 {
            transaction.rollback()?;
            return Ok(false);
        }
        if let Some(run_id) = run_id {
            transaction.execute(
                "UPDATE task_runs SET claim_expires = MAX(COALESCE(claim_expires, 0), ?1) WHERE id = ?2",
                params![expires, run_id],
            )?;
        }
        append_event(
            &transaction,
            &board,
            task_id,
            run_id,
            "claim_extended",
            Some(json!({
                "worker_pid": worker_pid,
                "claim_expires": expires,
                "now": now,
            })),
        )?;
        transaction.commit()?;
        Ok(true)
    }

    /// Reclaim one running task whose worker died or exceeded `max_runtime_seconds`.
    /// Clears the claim/pid, closes the active run with `outcome`, emits `event_kind`,
    /// and (when `count_failure`) increments the failure breaker, auto-blocking with
    /// `gave_up` at `failure_limit`.
    #[allow(clippy::too_many_arguments)]
    pub fn reclaim_running_task_at(
        &self,
        board: &str,
        task_id: &str,
        expected_pid: Option<i64>,
        expected_lock: Option<&str>,
        outcome: &str,
        event_kind: &str,
        error: &str,
        payload: Value,
        failure_limit: i64,
        count_failure: bool,
        now: i64,
    ) -> KanbanResult<Option<ReclaimRecord>> {
        let options = ReclaimOptions {
            count_failure,
            force_block: false,
            stamp_error: count_failure,
        };
        self.reclaim_running_task_with_options_at(
            board,
            task_id,
            expected_pid,
            expected_lock,
            outcome,
            event_kind,
            error,
            payload,
            failure_limit,
            options,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reclaim_running_task_with_options_at(
        &self,
        board: &str,
        task_id: &str,
        expected_pid: Option<i64>,
        expected_lock: Option<&str>,
        outcome: &str,
        event_kind: &str,
        error: &str,
        payload: Value,
        failure_limit: i64,
        options: ReclaimOptions,
        now: i64,
    ) -> KanbanResult<Option<ReclaimRecord>> {
        let board = validate_board_slug(board)?;
        let error = error.chars().take(500).collect::<String>();
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        if task.status != "running" {
            transaction.rollback()?;
            return Ok(None);
        }
        let retry_status =
            Self::claimed_source_status(&transaction, &board, task_id, task.current_run_id)?
                .filter(|status| matches!(status.as_str(), "ready" | "review"))
                .unwrap_or_else(|| {
                    if task.status == "review" {
                        "review".to_owned()
                    } else {
                        "ready".to_owned()
                    }
                });
        let changed = transaction.execute(
            "UPDATE tasks SET status = ?1, claim_lock = NULL, claim_expires = NULL, \
             worker_pid = NULL, worker_started_at = NULL, last_heartbeat_at = NULL, \
             current_run_id = NULL \
             WHERE board = ?2 AND id = ?3 AND status = 'running' \
             AND worker_pid IS ?4 AND claim_lock IS ?5",
            params![retry_status, board, task_id, expected_pid, expected_lock],
        )?;
        if changed != 1 {
            transaction.rollback()?;
            return Ok(None);
        }
        let mut event_payload = payload;
        if let Some(object) = event_payload.as_object_mut() {
            object.insert("retry_status".to_owned(), json!(retry_status));
        }
        Self::end_run(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            outcome,
            outcome,
            Some(&error),
            Some(&event_payload),
            Some("dispatcher"),
            now,
        )?;
        append_event(
            &transaction,
            &board,
            task_id,
            task.current_run_id,
            event_kind,
            Some(event_payload),
        )?;
        let mut failures: i64 = transaction.query_row(
            "SELECT consecutive_failures FROM tasks WHERE board = ?1 AND id = ?2",
            params![board, task_id],
            |row| row.get(0),
        )?;
        let mut auto_blocked = false;
        if options.count_failure || options.force_block {
            failures = failures.saturating_add(1);
            let limit = failure_limit.max(1);
            auto_blocked = options.force_block || failures >= limit;
            if auto_blocked {
                transaction.execute(
                    "UPDATE tasks SET status = 'blocked', consecutive_failures = ?1, \
                     last_failure_error = ?2 WHERE board = ?3 AND id = ?4",
                    params![failures, error, board, task_id],
                )?;
                append_event(
                    &transaction,
                    &board,
                    task_id,
                    task.current_run_id,
                    "gave_up",
                    Some(json!({
                        "failures": failures,
                        "effective_limit": limit,
                        "error": error,
                        "trigger_outcome": outcome,
                        "retry_status": retry_status,
                    })),
                )?;
            } else {
                transaction.execute(
                    "UPDATE tasks SET consecutive_failures = ?1, last_failure_error = ?2 \
                     WHERE board = ?3 AND id = ?4",
                    params![failures, error, board, task_id],
                )?;
            }
        } else if options.stamp_error {
            transaction.execute(
                "UPDATE tasks SET last_failure_error = ?1 WHERE board = ?2 AND id = ?3",
                params![error, board, task_id],
            )?;
        }
        transaction.commit()?;
        Ok(Some(ReclaimRecord {
            task_id: task_id.to_owned(),
            retry_status,
            failures,
            auto_blocked,
        }))
    }

    /// Record a failed spawn: restore source lane, release claim, close run and book the
    /// failure; trips the circuit breaker to blocked + `gave_up` at `failure_limit`.
    pub fn record_spawn_failure(
        &self,
        board: &str,
        task_id: &str,
        run_id: Option<i64>,
        error: &str,
        failure_limit: i64,
        now: i64,
    ) -> KanbanResult<SpawnFailureRecord> {
        let board = validate_board_slug(board)?;
        let error = error.chars().take(500).collect::<String>();
        let mut connection = self.transaction()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = Self::get_task_in_board(&transaction, &board, task_id)?;
        let failures: i64 = transaction.query_row(
            "SELECT consecutive_failures FROM tasks WHERE board = ?1 AND id = ?2",
            params![board, task_id],
            |row| row.get(0),
        )?;
        let failures = failures.saturating_add(1);
        let retry_status = Self::claimed_source_status(&transaction, &board, task_id, run_id)?
            .filter(|status| matches!(status.as_str(), "ready" | "review"))
            .unwrap_or_else(|| {
                if task.status == "review" {
                    "review".to_owned()
                } else {
                    "ready".to_owned()
                }
            });
        let limit = failure_limit.max(1);
        let auto_blocked = failures >= limit;
        if auto_blocked {
            transaction.execute(
                "UPDATE tasks SET status = 'blocked', claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, current_run_id = NULL, consecutive_failures = ?1, \
                 last_failure_error = ?2 WHERE board = ?3 AND id = ?4",
                params![failures, error, board, task_id],
            )?;
            Self::end_run(
                &transaction,
                &board,
                task_id,
                run_id,
                "gave_up",
                "gave_up",
                Some(&error),
                Some(&json!({
                    "failures": failures,
                    "effective_limit": limit,
                    "error": error,
                    "trigger_outcome": "spawn_failed",
                    "retry_status": retry_status,
                })),
                Some("dispatcher"),
                now,
            )?;
            append_event(
                &transaction,
                &board,
                task_id,
                run_id,
                "spawn_failed",
                Some(json!({"error": error, "failures": failures, "retry_status": retry_status})),
            )?;
            append_event(
                &transaction,
                &board,
                task_id,
                run_id,
                "gave_up",
                Some(json!({
                    "failures": failures,
                    "effective_limit": limit,
                    "error": error,
                    "trigger_outcome": "spawn_failed",
                    "retry_status": retry_status,
                })),
            )?;
        } else {
            transaction.execute(
                "UPDATE tasks SET status = ?1, claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, current_run_id = NULL, consecutive_failures = ?2, \
                 last_failure_error = ?3 WHERE board = ?4 AND id = ?5",
                params![retry_status, failures, error, board, task_id],
            )?;
            Self::end_run(
                &transaction,
                &board,
                task_id,
                run_id,
                "spawn_failed",
                "spawn_failed",
                Some(&error),
                Some(&json!({
                    "failures": failures,
                    "retry_status": retry_status,
                    "error": error,
                })),
                Some("dispatcher"),
                now,
            )?;
            append_event(
                &transaction,
                &board,
                task_id,
                run_id,
                "spawn_failed",
                Some(json!({
                    "error": error,
                    "failures": failures,
                    "retry_status": retry_status,
                })),
            )?;
        }
        transaction.commit()?;
        Ok(SpawnFailureRecord {
            task_id: task_id.to_owned(),
            failures,
            retry_status,
            auto_blocked,
        })
    }

    /// Ensure the task can be observed by a dispatcher without tenant filter.
    pub fn task_for_dispatch(&self, board: &str, task_id: &str) -> KanbanResult<Task> {
        let board = validate_board_slug(board)?;
        let connection = self.connection()?;
        Self::get_task_in_board(&connection, &board, task_id)
    }

    /// Public operator task view used by tests/CLI.
    pub fn peek_task(&self, board: &str, task_id: &str) -> KanbanResult<Task> {
        self.get_task(board, &KanbanActor::operator("dispatcher"), task_id)
    }

    /// Current unix time helper exposed for callers that need the same clock.
    pub fn current_time() -> i64 {
        now_secs()
    }
}
