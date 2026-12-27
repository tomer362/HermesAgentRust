#![forbid(unsafe_code)]

mod approval;
mod cron_claims;
mod cron_executions;
mod cron_history;
mod cron_inbox;
mod cron_incidents;
mod cron_notepad;
mod delivery_ledger;
mod delivery_queue;
mod discord_recovery;
mod gateway_admission;
mod hosted_room_attachments;
mod hosted_room_context;
mod hosted_room_driver;
mod hosted_room_log;
mod hosted_rooms;
mod insights;
mod kanban;
mod kanban_dispatch;
mod kanban_notify;
mod kanban_workspace;
mod message_reactions;
mod outbound_webhook_queue;
mod prompt_refresh;
mod response_store;
mod run_idempotency;
mod session_dashboard;
mod session_mirror;
mod session_projection;
mod session_resources;
mod session_search;
mod state_meta;
mod store_health;
mod subagent_status;
mod tool_pin;
mod usage_analytics;
pub mod verification_evidence;
mod webhook_ledger;

pub use approval::{SqliteApprovalGrants, read_permanent_approvals};
pub use cron_claims::{CronClaim, CronOutcome, SqliteCronClaims};
pub use cron_executions::{
    CronExecution, CronExecutions, HANDOFF_ADOPTION_GRACE_SECONDS,
    MAX_TERMINAL_EXECUTIONS as MAX_TERMINAL_CRON_EXECUTIONS,
};
pub use cron_history::{CronRunRecord, cron_run_history};
pub use cron_inbox::{INBOX_MARKER as CRON_INBOX_MARKER, file_cron_inbox};
pub use cron_incidents::{
    INCIDENT_STATES, Incident, ack_incident, classify_failure_type,
    close_incidents_for_recovered_job, close_incidents_for_recovered_job_at, error_signature,
    get_incident, incident_id, list_incidents, set_incident_state, set_incident_state_at,
    upsert_incident, upsert_incident_at,
};
pub use cron_notepad::{
    CronNotepad, MAX_JOB_TOTAL_BYTES, MAX_KEY_CHARS, MAX_VALUE_BYTES, Note, NotepadError,
    clear_notepad,
};
pub use delivery_ledger::{
    ABANDONED_RETENTION_SECONDS, ClaimedObligation, CrashLeftReply, DeliveryLedgerRecord,
    DeliveryState, FLOOD_ERROR_PREFIX, FLOOD_MARKER, FLOOD_RETRY_CAP_SECONDS,
    FLOOD_RETRY_DEFAULT_SECONDS, FLOOD_RETRY_SLACK_SECONDS, FailedObligationRow, MAX_ATTEMPTS,
    MAX_ERROR_CHARS, MAX_ROWS, NewObligation, OBLIGATION_RETENTION_SECONDS, OwnerStamp,
    RECONNECTED_MARKER, RECOVERED_MARKER, RecordedOwner, RetryCandidate, RetryDue,
    STALE_AFTER_SECONDS, SqliteDeliveryLedger, flood_not_before, flood_retry_delay,
    flood_wait_seconds, is_flood_error,
};
pub use delivery_queue::{
    DeliveryQueue, DeliveryQueueStatus, MAX_TERMINAL_DELIVERIES as MAX_TERMINAL_DELIVERIES_QUEUE,
    QueuedDelivery, redact_queue_error,
};
pub use discord_recovery::{
    ACTIVE_CLAIM_MINUTES as DISCORD_ACTIVE_CLAIM_MINUTES, DISCORD_RECOVERY_DB,
    RETENTION_DAYS as DISCORD_RECOVERY_RETENTION_DAYS, RecoveryMessage, RecoveryScan,
    SqliteDiscordRecovery, discord_recovery_path,
};
pub use gateway_admission::{
    ADMISSION_QUEUE_MAX, AdmissionDecision, AdmissionStatus, GatewayAdmission,
    MAX_TERMINAL_ADMISSIONS, admit_gateway_admission, cancel_gateway_admissions,
    gateway_admission_by_seq, mark_gateway_admission_running, pending_gateway_admissions,
    recover_running_gateway_admissions, settle_gateway_admission,
};
pub use hosted_room_attachments::{
    AttachmentData, AttachmentManifestEntry, AttachmentRecord,
    MAX_ATTACHMENT_BYTES as MAX_HOSTED_ATTACHMENT_BYTES, MAX_ATTACHMENTS_PER_MESSAGE,
    MAX_MESSAGE_ATTACHMENT_BYTES, MAX_TASK_ATTACHMENT_BYTES, MAX_TASK_ATTACHMENTS,
    UNCOMMITTED_TTL_SECONDS, abort_attachment_commit, commit_attachment_message, put_attachment,
    read_attachment, validate_manifest, validate_task_manifest,
};
pub use hosted_room_context::{
    CONTEXT_EVENT_KIND, MAX_NOTES_BYTES, MAX_PURPOSE_CHARS, ROUTING_MODES, context_from_payload,
    room_context, set_hosted_room_context, validate_context,
};
pub use hosted_room_driver::{
    DriverLease, DriverRecovery, DriverTaskAttempt, DriverTaskId, acquire_driver_lease,
    admit_driver_task, begin_driver_task_cancel, cancel_driver_task, complete_driver_task_cancel,
    defer_indeterminate_driver_task, discard_hosted_room_task, get_driver_task, list_driver_tasks,
    recover_driver_tasks, release_driver_lease, renew_driver_lease,
    requeue_indeterminate_driver_task, resolve_indeterminate_driver_task, retry_hosted_room_task,
    settle_driver_task, start_driver_task, stop_hosted_room_work,
};
pub use hosted_room_log::{
    HostedRoomEvent, HostedRoomRecord, append_hosted_room_event, claim_hosted_room_authority,
    create_hosted_room, disband_hosted_room, hosted_room_authority_claim,
    hosted_room_authority_permits, hosted_room_record, list_hosted_rooms, read_hosted_room_events,
    rename_hosted_room,
};
pub use hosted_rooms::{
    HostedRoomPeerRoute, RoomGrantScope, delete_peer_routes, existing_peer_route, list_peer_routes,
    peer_room_grant_is_current, reserve_peer_room, revoke_room_grant_scope, room_grant_is_revoked,
    save_peer_route, shared_state_path,
};
pub use insights::{
    InsightsActivity, InsightsModel, InsightsOverview, InsightsPlatform, InsightsReport,
    InsightsSkill, InsightsSkills, InsightsTool, InsightsTopSession, day_label,
    format_duration_compact, insights_report, thousands,
};
pub use kanban::{
    Attachment, BLOCK_RECURRENCE_LIMIT, Board, Comment, CompleteInput, CompleteOutcome,
    CreateOutcome, DEFAULT_BOARD, Event, KanbanActor, KanbanError, KanbanResult, KanbanStore,
    MAX_ATTACHMENT_BYTES, NewTask, RequestChangesOutcome, ReviewInput, Run, Task, TaskQuery,
    VALID_BLOCK_KINDS, VALID_STATUSES, VALID_WORKSPACE_KINDS,
};
pub use kanban_dispatch::SpawnFailureRecord;
pub use kanban_notify::{NOTIFY_DELIVERY_MODES, NewNotifySub, NotifyEventClaim, NotifySub};
pub use kanban_workspace::{is_managed_scratch_path, managed_workspace_roots};
pub use message_reactions::{
    StoredReaction, latest_row_id as latest_message_row_id, message_role,
    set_reaction as set_message_reaction, store_exists as session_store_exists,
};
pub use outbound_webhook_queue::{
    MAX_OUTBOUND_QUEUE_ROWS, OutboundQueuedDelivery, SqliteOutboundWebhookQueue,
};
pub use prompt_refresh::{
    applied_prompt_epoch, compression_tip, count_sessions_with_stored_prompt, prompt_refresh_epoch,
    request_prompt_refresh, stamp_prompt_epoch,
};
pub use response_store::{IDENTITY_RETENTION_FACTOR, MAX_STORED_RESPONSES, SqliteResponseStore};
pub use run_idempotency::{
    ACKNOWLEDGED_RETENTION_SECONDS, FindOrClose, Lookup, MAX_STATUS_GRANT_TTL_SECONDS,
    RETENTION_SECONDS, Reservation, RunRecord, SqliteRunStore,
};
pub use session_dashboard::{
    BulkDeleteOutcome, DashboardAroundPage, DashboardListPage, DashboardListQuery, DashboardPatch,
    DashboardPruneQuery, DashboardSearchQuery, DashboardSession, DashboardSessionError,
    DashboardTimelineEntry, DashboardTimelinePage, ImportOutcome, PruneOutcome, ReceiptIdentity,
    SessionLease, SessionMutationSnapshot, acquire_session_lease, count_empty_sessions,
    dashboard_bulk_delete, dashboard_delete_session, dashboard_import_sessions,
    dashboard_latest_descendant, dashboard_list_sessions, dashboard_mutation_snapshot,
    dashboard_owner_backfill, dashboard_patch_session, dashboard_prune_sessions,
    dashboard_search_sessions, dashboard_session_detail, dashboard_session_messages,
    dashboard_session_messages_around, dashboard_session_timeline, delete_empty_sessions,
    validate_dashboard_import,
};
pub use session_mirror::{
    append_mirror_message, find_origin_session, find_session_for_origin, session_mirror_messages,
};
pub use session_projection::{
    project_message_for_display, project_messages_for_display, timeline_prompt_preview,
};
pub use session_resources::{
    ApiSession, ForkSession, GatewaySessionIdentity, LockUpdate, MAX_SESSION_ID_CHARS,
    MAX_TITLE_LENGTH, MessagePage, NewSession, SessionListQuery, SessionPage, SessionPatch,
    SessionResourceError, clear_session_tombstone, create_session_api, delete_session_api,
    fork_session_api, get_session_api, list_sessions_api, patch_session_api,
    record_gateway_session_identity, reopen_session, sanitize_title, session_by_title,
    session_history_messages, session_messages_api, session_model_config, session_tombstoned,
    set_session_lock_api,
};
pub use session_search::{
    AnchoredView, AnchoredWindow, BOUNDARY_END_REASONS, DEMOTED_SOURCES, HIDDEN_SOURCES,
    MessageSearchHit, MessageSearchOptions, MessageState, MessageVisibility, SessionMessage,
    SessionMeta, SessionReader, SessionSearchHit, any_term_query, or_relaxed_query,
    sanitize_fts_query, search_sessions,
};
pub use state_meta::{
    SqliteStateMeta, state_meta_get_sync, state_meta_list_prefix, state_meta_set_sync,
};
pub use store_health::{
    RecoveryInspection, fts_storage_compact, inspect_session_database, session_store_health,
};
pub use subagent_status::{
    SUBAGENT_LINEAGE_STATUS_KEY, SUBAGENT_STATUS_PREFIX, SqliteSubagentJournal,
    list_subagent_statuses, load_subagent_status, save_subagent_status, status_key,
    update_subagent_lineage_status,
};
pub use tool_pin::{stored_tool_pin, write_tool_pin};
pub use verification_evidence::{
    ProjectFacts, VerificationEvidence, VerificationStatus, classify_verification_command,
    ledger_enabled, mark_workspace_edited, project_facts, record_terminal_result,
    record_verify_run, verification_status,
};
pub use usage_analytics::{
    AuxTaskUsage, DailyUsage, UsageAnalyticsReport, UsageRouteRow, usage_analytics_report,
};
pub use webhook_ledger::{
    CoalescePendingRow, MAX_COALESCE_ROWS as MAX_WEBHOOK_COALESCE_ROWS,
    MAX_LEDGER_ROWS as MAX_WEBHOOK_LEDGER_ROWS, MAX_RATE_ROWS as MAX_WEBHOOK_RATE_ROWS,
    SqliteWebhookLedger, WebhookReceipt,
};

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, SessionId};
use hermes_runtime::compaction::{Compaction, CompactionGuard};
use hermes_runtime::pricing::UsageRecord;
use hermes_runtime::{AdapterError, Session};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
#[error("session was not found")]
pub struct SessionNotFound;

pub struct SqliteSession {
    id: SessionId,
    db_path: PathBuf,
    lock: Arc<File>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionMetadata {
    pub source: Option<String>,
    pub parent_session_id: Option<SessionId>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub end_reason: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub estimated_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub cost_status: Option<String>,
    pub cost_source: Option<String>,
    pub pricing_version: Option<String>,
    pub billing_provider: Option<String>,
    pub billing_base_url: Option<String>,
    pub billing_mode: Option<String>,
    pub api_call_count: Option<i64>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub git_repo_root: Option<String>,
    pub user_id: Option<String>,
    pub session_key: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub thread_id: Option<String>,
    pub display_name: Option<String>,
    /// JSON text exactly as stored by Python (validated to parse).
    pub origin_json: Option<String>,
    /// JSON object text exactly as stored by Python (validated to parse).
    pub model_config_json: Option<String>,
    /// The assembled system prompt Python persisted for the session.
    pub system_prompt: Option<String>,
    /// Python's `tools[]` freeze pin text, retained as imported profile metadata.
    pub tool_names: Option<String>,
    /// Native Python session archive state, retained as imported profile metadata.
    pub archived: bool,
    /// Whether native Python's idle sweep archived the session.
    pub auto_archived: bool,
    /// Native Python session pin state, retained as imported profile metadata.
    pub pinned: bool,
    /// Python activity/compression/handoff and session-state columns (all optional or
    /// defaulted, matching the upstream schema).
    pub created_source: Option<String>,
    pub expiry_finalized: bool,
    pub runtime_revision: Option<i64>,
    pub runtime_generation: Option<i64>,
    pub git_metadata_generation: Option<i64>,
    pub title_source: Option<String>,
    pub last_activity_at: Option<f64>,
    pub last_activity_description: Option<String>,
    pub last_activity_provenance: Option<String>,
    pub handoff_state: Option<String>,
    pub handoff_platform: Option<String>,
    pub handoff_error: Option<String>,
    pub compression_failure_cooldown_until: Option<f64>,
    pub compression_failure_error: Option<String>,
    pub compression_fallback_streak: Option<i64>,
    pub compression_ineffective_count: Option<i64>,
    pub compression_recovery_deadline: Option<f64>,
    pub compression_overload_streak: Option<i64>,
    pub profile_name: Option<String>,
    pub transport_profile: Option<String>,
    pub rewind_count: Option<i64>,
    pub hidden: bool,
    pub last_read_at: Option<f64>,
    pub transcript_revision: Option<i64>,
    pub prompt_cache_clock: Option<String>,
}

/// Metadata-only row returned by the profile-local session inventory.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionListingEntry {
    pub session_id: String,
    pub title: Option<String>,
    pub source: Option<String>,
    pub message_count: u64,
    pub last_active: f64,
    pub pinned: bool,
    pub workspace: Option<String>,
    pub archived: bool,
    pub hidden: bool,
    /// First active user message, when the store keeps message content.
    pub preview: Option<String>,
}

/// Query for the profile session inventory (`hermes sessions list`).
#[derive(Clone, Debug)]
pub struct SessionFilters {
    /// Maximum rows returned. `0` returns no rows (upstream `--limit 0` is `LIMIT 0`, with no
    /// truncation probe); callers that want to detect truncation ask for `limit + 1`.
    pub limit: u32,
    /// Include automated sources (cron, webhook, ...) and empty sessions.
    pub show_all: bool,
    pub source: Option<String>,
    pub title: Option<String>,
    /// Case-insensitive substring of the workspace (git root, else cwd).
    pub workspace: Option<String>,
    pub min_messages: Option<i64>,
    pub max_messages: Option<i64>,
    pub min_tokens: Option<i64>,
    pub max_tokens: Option<i64>,
    pub min_cost: Option<f64>,
    pub max_cost: Option<f64>,
    pub min_tool_calls: Option<i64>,
    pub max_tool_calls: Option<i64>,
    pub newer_than: Option<f64>,
    pub before: Option<f64>,
    pub after: Option<f64>,
    pub end_reason: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub user: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub branch: Option<String>,
    /// Include archived rows in the inventory (default: hide them).
    pub include_archived: bool,
    /// Include hidden rows in the inventory (default: hide them).
    pub include_hidden: bool,
}

impl Default for SessionFilters {
    fn default() -> Self {
        Self {
            limit: 20,
            show_all: false,
            source: None,
            title: None,
            workspace: None,
            min_messages: None,
            max_messages: None,
            min_tokens: None,
            max_tokens: None,
            min_cost: None,
            max_cost: None,
            min_tool_calls: None,
            max_tool_calls: None,
            newer_than: None,
            before: None,
            after: None,
            end_reason: None,
            cwd: None,
            model: None,
            provider: None,
            user: None,
            chat_id: None,
            chat_type: None,
            branch: None,
            include_archived: false,
            include_hidden: false,
        }
    }
}

/// Delete every row a session owns. Tables that this store has not created yet are skipped, so
/// the same helper serves an open session and an older store.
fn delete_session_rows(connection: &Connection, id: &str) -> Result<(), AdapterError> {
    for table in [
        "messages",
        "compactions",
        "compaction_guards",
        "started_tools",
        "session_metadata",
        "session_model_usage",
    ] {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if exists {
            connection.execute(&format!("DELETE FROM {table} WHERE session_id = ?1"), [id])?;
        }
    }
    Ok(())
}

/// Delete a session's rows without opening it as a resumable session (used for empty sessions).
pub fn delete_session_records(root: &Path, id: &str) -> Result<(), AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("store must be a regular file").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut connection = connect(&db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    delete_session_rows(&transaction, id)?;
    transaction.commit()?;
    Ok(())
}

/// Write a consistent `VACUUM INTO` snapshot of an existing SQLite store to `destination`.
/// The source may have active `-wal`/`-shm` sidecars; the snapshot is self-contained.
pub fn snapshot_database(source: &Path, destination: &Path) -> Result<(), AdapterError> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("store must be a regular file").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::other("store not found").into());
        }
        Err(error) => return Err(error.into()),
    }
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("snapshot destination has no parent directory"))?;
    let source_path = fs::canonicalize(source)?;
    let destination_path = if destination.exists() {
        fs::canonicalize(destination)?
    } else {
        fs::canonicalize(parent)?.join(
            destination
                .file_name()
                .ok_or_else(|| io::Error::other("snapshot destination has no file name"))?,
        )
    };
    if source_path == destination_path {
        return Err(io::Error::other("snapshot destination must differ from the source").into());
    }
    // Build the snapshot beside the destination and only replace it once VACUUM INTO succeeded, so
    // an existing snapshot survives a failed attempt.
    let staging = tempfile::TempDir::new_in(parent)?;
    // VACUUM INTO opens its target with the connection's NOFOLLOW flag, so resolve symlinks first.
    let target = staging.path().canonicalize()?.join("snapshot.db");
    let connection = connect_existing(source)?;
    vacuum_into_private(&connection, &target)?;
    drop(connection);
    fs::rename(&target, destination)?;
    Ok(())
}

/// Convert an existing SQLite store between `WAL` and `DELETE` journal modes and return the mode
/// SQLite reports afterwards. A missing file is refused; nothing is created.
pub fn set_journal_mode(path: &Path, mode: &str, force: bool) -> Result<String, AdapterError> {
    if !matches!(mode, "delete" | "wal") {
        return Err(io::Error::other("journal mode must be 'delete' or 'wal'").into());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("store must be a regular file").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::Error::other("store not found").into());
        }
        Err(error) => return Err(error.into()),
    }
    // Read only the magic prefix: a multi-GB store must not be loaded to check 16 bytes.
    let mut header = [0u8; 16];
    {
        use std::io::Read as _;
        fs::File::open(path)?.read_exact(&mut header)?;
    }
    if &header != b"SQLite format 3\0" {
        return Err(io::Error::other("store is not a SQLite database").into());
    }
    if !force {
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = sqlite_sidecar(path, suffix);
            if fs::metadata(&sidecar).is_ok_and(|metadata| metadata.len() > 0) {
                return Err(io::Error::other(format!(
                    "store has an active SQLite {suffix} sidecar; stop writers or pass --force"
                ))
                .into());
            }
        }
    }
    let connection = Connection::open_with_flags(
        resolve_parent(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let actual: String =
        connection.query_row(&format!("PRAGMA journal_mode = {mode}"), [], |row| {
            row.get(0)
        })?;
    if actual.to_ascii_lowercase() != mode {
        return Err(io::Error::other(format!(
            "journal mode did not switch: SQLite reports {actual}"
        ))
        .into());
    }
    Ok(actual)
}

/// Result of `clean_stale_tool_call_markers`.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkerPurge {
    pub dry_run: bool,
    pub rows_affected: usize,
    pub row_ids: Vec<i64>,
    pub backup_path: Option<String>,
}

fn stale_tool_call_marker(content: &str) -> bool {
    let text = content.trim();
    if text.len() < 3 || !text.starts_with('[') || !text.ends_with(']') {
        return false;
    }
    let inner = &text[1..text.len() - 1];
    let mut chars = inner.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-'))
}

/// Permanently clear bare tool-call marker content (`[memory]`) from assistant tool-call rows,
/// optionally taking a `VACUUM INTO` backup first. Only the payload's `content` field changes.
pub fn clean_stale_tool_call_markers(
    root: &Path,
    dry_run: bool,
    backup: bool,
) -> Result<MarkerPurge, AdapterError> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(MarkerPurge {
            dry_run,
            rows_affected: 0,
            row_ids: Vec::new(),
            backup_path: None,
        });
    }
    let find = |connection: &Connection| -> rusqlite::Result<Vec<(i64, String)>> {
        let mut statement =
            connection.prepare("SELECT sequence, payload FROM messages WHERE active = 1")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (sequence, payload) = row?;
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            if value.get("role").and_then(serde_json::Value::as_str) != Some("assistant_tool_calls")
            {
                continue;
            }
            if value
                .get("content")
                .and_then(serde_json::Value::as_str)
                .is_some_and(stale_tool_call_marker)
            {
                found.push((sequence, payload));
            }
        }
        Ok(found)
    };
    let report = |affected: &[(i64, String)], backup_path: Option<String>| MarkerPurge {
        dry_run,
        rows_affected: affected.len(),
        row_ids: affected.iter().map(|(sequence, _)| *sequence).collect(),
        backup_path,
    };
    if dry_run {
        let connection = connect_existing(&db_path)?;
        return Ok(report(&find(&connection)?, None));
    }
    let mut connection = connect(&db_path)?;
    if find(&connection)?.is_empty() {
        return Ok(report(&[], None));
    }
    // VACUUM cannot run inside a transaction. The backup precedes every change this call makes,
    // which is all a backup has to guarantee; the rows are rescanned under the write lock below.
    let backup_path = if backup {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = db_path.with_file_name(format!(
            "{}.pre-clean-markers-backup-{stamp}",
            db_path.file_name().unwrap_or_default().to_string_lossy()
        ));
        vacuum_into_private(&connection, &path)?;
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let affected = find(&transaction)?;
    for (sequence, payload) in &affected {
        let mut value: serde_json::Value = serde_json::from_str(payload)?;
        value["content"] = serde_json::Value::String(String::new());
        transaction.execute(
            "UPDATE messages SET payload = ?2 WHERE sequence = ?1",
            params![sequence, value.to_string()],
        )?;
    }
    transaction.commit()?;
    Ok(report(&affected, backup_path))
}

/// Aggregate local usage across a profile: session counters plus the per-model ledger.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageSummary {
    pub sessions: u64,
    pub api_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost_usd: f64,
    pub actual_cost_usd: f64,
    pub models: Vec<ModelUsageSummary>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelUsageSummary {
    pub model: String,
    pub provider: String,
    pub api_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost_usd: f64,
    pub actual_cost_usd: f64,
}

/// Read aggregate usage from an existing store; a missing store is empty.
pub fn usage_summary(root: &Path) -> Result<UsageSummary, AdapterError> {
    let empty = UsageSummary {
        sessions: 0,
        api_calls: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: 0,
        estimated_cost_usd: 0.0,
        actual_cost_usd: 0.0,
        models: Vec::new(),
    };
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(empty),
        Err(error) => return Err(error.into()),
    };
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(empty),
        Err(error) => return Err(error.into()),
    }
    check_local_file(&db_path, true)?;
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    let mut summary = empty;
    if has_table("session_metadata")? {
        summary = connection.query_row(
            "SELECT COUNT(*), COALESCE(SUM(api_call_count), 0), COALESCE(SUM(input_tokens), 0), \
             COALESCE(SUM(output_tokens), 0), COALESCE(SUM(cache_read_tokens), 0), \
             COALESCE(SUM(cache_write_tokens), 0), COALESCE(SUM(reasoning_tokens), 0), \
             COALESCE(SUM(estimated_cost_usd), 0), COALESCE(SUM(actual_cost_usd), 0) \
             FROM session_metadata",
            [],
            |row| {
                Ok(UsageSummary {
                    sessions: row.get::<_, i64>(0)? as u64,
                    api_calls: row.get::<_, i64>(1)? as u64,
                    input_tokens: row.get::<_, i64>(2)? as u64,
                    output_tokens: row.get::<_, i64>(3)? as u64,
                    cache_read_tokens: row.get::<_, i64>(4)? as u64,
                    cache_write_tokens: row.get::<_, i64>(5)? as u64,
                    reasoning_tokens: row.get::<_, i64>(6)? as u64,
                    estimated_cost_usd: row.get(7)?,
                    actual_cost_usd: row.get(8)?,
                    models: Vec::new(),
                })
            },
        )?;
    }
    if has_table("session_model_usage")? {
        let mut statement = connection.prepare(
            "SELECT model, billing_provider, COALESCE(SUM(api_call_count), 0), \
             COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
             COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), \
             COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(estimated_cost_usd), 0), \
             COALESCE(SUM(actual_cost_usd), 0) \
             FROM session_model_usage GROUP BY model, billing_provider \
             ORDER BY COALESCE(SUM(estimated_cost_usd), 0) DESC, model",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(ModelUsageSummary {
                model: row.get(0)?,
                provider: row.get(1)?,
                api_calls: row.get::<_, i64>(2)? as u64,
                input_tokens: row.get::<_, i64>(3)? as u64,
                output_tokens: row.get::<_, i64>(4)? as u64,
                cache_read_tokens: row.get::<_, i64>(5)? as u64,
                cache_write_tokens: row.get::<_, i64>(6)? as u64,
                reasoning_tokens: row.get::<_, i64>(7)? as u64,
                estimated_cost_usd: row.get(8)?,
                actual_cost_usd: row.get(9)?,
            })
        })?;
        summary.models = rows.collect::<Result<Vec<_>, _>>()?;
    }
    Ok(summary)
}

/// Run `PRAGMA optimize` and `VACUUM` on an existing profile session store. A missing store is a
/// no-op, and the database is never created by this call.
pub fn optimize_session_store(root: &Path) -> Result<(), AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let connection = connect(&db_path)?;
    connection.execute_batch("PRAGMA optimize; VACUUM;")?;
    Ok(())
}

/// Aggregate session/message/source counts for `hermes sessions stats`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStats {
    pub sessions: u64,
    pub messages: u64,
    /// Non-empty source counts, sorted by source name.
    pub sources: Vec<(String, u64)>,
    pub database_bytes: u64,
}

impl SessionStats {
    fn empty() -> Self {
        Self {
            sessions: 0,
            messages: 0,
            sources: Vec::new(),
            database_bytes: 0,
        }
    }
}

/// Read aggregate counts from an existing Rust profile database without loading message content
/// or creating a profile/database. Archived and auto-archived sessions are excluded from the
/// session count when their columns exist; every stored message row is counted.
pub fn session_stats(root: &Path) -> Result<SessionStats, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SessionStats::empty()),
        Err(error) => return Err(error.into()),
    };
    if !root.is_dir() {
        return Err(io::Error::other("profile path must be a directory").into());
    }
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SessionStats::empty()),
        Err(error) => return Err(error.into()),
    }
    check_local_file(&db_path, true)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        match fs::symlink_metadata(sqlite_sidecar(&db_path, suffix)) {
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "session database has an active SQLite {suffix} sidecar; stats requires a clean snapshot"
                ))
                .into());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    let columns = |table: &str| -> rusqlite::Result<std::collections::HashSet<String>> {
        let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
        statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect()
    };
    let has_messages = has_table("messages")?;
    let has_metadata = has_table("session_metadata")?;
    let message_columns = if has_messages {
        columns("messages")?
    } else {
        Default::default()
    };
    let metadata_columns = if has_metadata {
        columns("session_metadata")?
    } else {
        Default::default()
    };
    let messages = if has_messages {
        connection.query_row("SELECT COUNT(*) FROM messages", [], |row| {
            row.get::<_, i64>(0)
        })? as u64
    } else {
        0
    };
    let archived_filter =
        if metadata_columns.contains("archived") && metadata_columns.contains("auto_archived") {
            " AND COALESCE(archived, 0) = 0 AND COALESCE(auto_archived, 0) = 0"
        } else {
            ""
        };
    let sessions = if has_metadata {
        connection.query_row(
            &format!("SELECT COUNT(*) FROM session_metadata WHERE 1 = 1{archived_filter}"),
            [],
            |row| row.get::<_, i64>(0),
        )? as u64
    } else if has_messages && message_columns.contains("session_id") {
        connection.query_row(
            "SELECT COUNT(DISTINCT session_id) FROM messages",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64
    } else {
        0
    };
    let mut sources = Vec::new();
    if has_metadata && metadata_columns.contains("source") {
        let mut statement = connection.prepare(&format!(
            "SELECT COALESCE(source, 'cli'), COUNT(*) FROM session_metadata \
             WHERE 1 = 1{archived_filter} GROUP BY COALESCE(source, 'cli')"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (source, count) = row?;
            if count > 0 {
                sources.push((source, count as u64));
            }
        }
    }
    sources.sort_by(|left, right| left.0.cmp(&right.0));
    let database_bytes = fs::metadata(&db_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    Ok(SessionStats {
        sessions,
        messages,
        sources,
        database_bytes,
    })
}

/// Result of resolving an interactive `/resume` target without acquiring its writer lease.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionTargetLookup {
    NotFound,
    Resolved(String),
    AmbiguousPrefix,
}

/// Resolve a session ID, exact title, or unique ID prefix in the profile's existing database.
/// This does not create a database or take a session lease; callers still use `SqliteSession::open`
/// for the authoritative existence check and lease acquisition before switching live state.
pub fn lookup_session_target(
    root: &Path,
    target: &str,
) -> Result<SessionTargetLookup, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SessionTargetLookup::NotFound);
        }
        Err(error) => return Err(error.into()),
    };
    let path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SessionTargetLookup::NotFound);
        }
        Err(error) => return Err(error.into()),
    }
    check_local_file(&path, true)?;
    let connection = connect(&path)?;
    let has_messages: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages')",
        [],
        |row| row.get(0),
    )?;
    let has_metadata: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    let exists = (has_messages
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
            [target],
            |row| row.get::<_, bool>(0),
        )?)
        || (has_metadata
            && connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1)",
                [target],
                |row| row.get::<_, bool>(0),
            )?);
    if exists {
        return Ok(SessionTargetLookup::Resolved(target.to_owned()));
    }

    let has_title: bool = has_metadata
        && connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_metadata') WHERE name = 'title')",
            [],
            |row| row.get(0),
        )?;
    if has_title {
        let title_id: Option<String> = connection
            .query_row(
                "SELECT sm.session_id FROM session_metadata sm \
                 WHERE sm.title = ?1 \
                 ORDER BY sm.started_at DESC, sm.session_id DESC LIMIT 1",
                [target],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = title_id {
            return Ok(SessionTargetLookup::Resolved(id));
        }
    }

    // Upstream accepts prefixes for canonical local IDs (including TUI epilogue IDs). The
    // Rust CLI's timestamp IDs use the same unambiguous prefix convention, so accept prefixes
    // for every nonempty query after exact ID/title matching.
    let escaped = target
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let sources = match (has_messages, has_metadata) {
        (true, true) => {
            "SELECT session_id FROM messages WHERE session_id LIKE ?1 ESCAPE '\\' \
             UNION SELECT session_id FROM session_metadata WHERE session_id LIKE ?1 ESCAPE '\\'"
        }
        (true, false) => "SELECT session_id FROM messages WHERE session_id LIKE ?1 ESCAPE '\\'",
        (false, true) => {
            "SELECT session_id FROM session_metadata WHERE session_id LIKE ?1 ESCAPE '\\'"
        }
        (false, false) => "SELECT NULL WHERE 0",
    };
    let mut statement = connection.prepare(&format!(
        "SELECT session_id FROM ({sources}) GROUP BY session_id ORDER BY session_id LIMIT 2"
    ))?;
    let matches = statement
        .query_map([format!("{escaped}%")], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    match matches.as_slice() {
        [id] => Ok(SessionTargetLookup::Resolved(id.clone())),
        [] => Ok(SessionTargetLookup::NotFound),
        _ => Ok(SessionTargetLookup::AmbiguousPrefix),
    }
}

/// List bounded session metadata from an existing Rust profile database without loading message
/// content or creating a profile/database. SQLite sidecars are rejected so a read cannot trigger
/// journal recovery or observe a partial WAL snapshot.
pub fn list_sessions(
    root: &Path,
    filters: &SessionFilters,
) -> Result<Vec<SessionListingEntry>, AdapterError> {
    let limit = filters.limit;
    let show_all = filters.show_all;
    let source_filter = filters.source.as_deref();
    let title_filter = filters.title.as_deref();
    let workspace_filter = filters
        .workspace
        .as_deref()
        .map(str::trim)
        .filter(|needle| !needle.is_empty());
    for value in [
        filters.min_cost,
        filters.max_cost,
        filters.newer_than,
        filters.before,
        filters.after,
    ]
    .into_iter()
    .flatten()
    {
        if !value.is_finite() {
            return Err(io::Error::other("session filter values must be finite numbers").into());
        }
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    if limit > 100_000 {
        return Err(io::Error::other("session list limit must be between 0 and 100000").into());
    }
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if !root.is_dir() {
        return Err(io::Error::other("profile path must be a directory").into());
    }
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    check_local_file(&db_path, true)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        match fs::symlink_metadata(sqlite_sidecar(&db_path, suffix)) {
            Ok(_) => return Err(io::Error::other(format!("session database has an active SQLite {suffix} sidecar; listing requires a clean snapshot")).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    let has_messages = has_table("messages")?;
    let has_metadata = has_table("session_metadata")?;
    if !has_messages && !has_metadata {
        return Ok(Vec::new());
    }
    let columns = |table: &str| -> rusqlite::Result<std::collections::HashSet<String>> {
        let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
        statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect()
    };
    let message_columns = if has_messages {
        columns("messages")?
    } else {
        Default::default()
    };
    let metadata_columns = if has_metadata {
        columns("session_metadata")?
    } else {
        Default::default()
    };
    if has_messages && !message_columns.contains("session_id") {
        return Err(io::Error::other(
            "unsupported session database: messages.session_id is missing",
        )
        .into());
    }
    if has_metadata && !metadata_columns.contains("session_id") {
        return Err(io::Error::other(
            "unsupported session database: session_metadata.session_id is missing",
        )
        .into());
    }
    let title = if metadata_columns.contains("title") {
        "sm.title"
    } else {
        "NULL"
    };
    let source = if metadata_columns.contains("source") {
        "sm.source"
    } else {
        "NULL"
    };
    let pinned = if metadata_columns.contains("pinned") {
        "sm.pinned"
    } else {
        "0"
    };
    let persisted_count = if metadata_columns.contains("message_count") {
        "sm.message_count"
    } else {
        "NULL"
    };
    let archived = if metadata_columns.contains("archived") {
        "COALESCE(sm.archived, 0)"
    } else {
        "0"
    };
    let hidden = if metadata_columns.contains("hidden") {
        "COALESCE(sm.hidden, 0)"
    } else {
        "0"
    };
    let workspace =
        if metadata_columns.contains("git_repo_root") && metadata_columns.contains("cwd") {
            "COALESCE(NULLIF(TRIM(sm.git_repo_root), ''), NULLIF(TRIM(sm.cwd), ''))"
        } else if metadata_columns.contains("git_repo_root") {
            "NULLIF(TRIM(sm.git_repo_root), '')"
        } else if metadata_columns.contains("cwd") {
            "NULLIF(TRIM(sm.cwd), '')"
        } else {
            "NULL"
        };
    let started = if metadata_columns.contains("started_at") {
        "sm.started_at"
    } else {
        "NULL"
    };
    let ended = if metadata_columns.contains("ended_at") {
        "sm.ended_at"
    } else {
        "NULL"
    };
    let input_tokens = if metadata_columns.contains("input_tokens") {
        "sm.input_tokens"
    } else {
        "NULL"
    };
    let output_tokens = if metadata_columns.contains("output_tokens") {
        "sm.output_tokens"
    } else {
        "NULL"
    };
    let actual_cost = if metadata_columns.contains("actual_cost_usd") {
        "sm.actual_cost_usd"
    } else {
        "NULL"
    };
    let estimated_cost = if metadata_columns.contains("estimated_cost_usd") {
        "sm.estimated_cost_usd"
    } else {
        "NULL"
    };
    let tool_calls = if metadata_columns.contains("tool_call_count") {
        "sm.tool_call_count"
    } else {
        "NULL"
    };
    let end_reason = if metadata_columns.contains("end_reason") {
        "sm.end_reason"
    } else {
        "NULL"
    };
    let cwd = if metadata_columns.contains("cwd") {
        "sm.cwd"
    } else {
        "NULL"
    };
    let model = if metadata_columns.contains("model") {
        "sm.model"
    } else {
        "NULL"
    };
    let provider = if metadata_columns.contains("billing_provider") {
        "sm.billing_provider"
    } else {
        "NULL"
    };
    let user_id = if metadata_columns.contains("user_id") {
        "sm.user_id"
    } else {
        "NULL"
    };
    let chat_id = if metadata_columns.contains("chat_id") {
        "sm.chat_id"
    } else {
        "NULL"
    };
    let chat_type = if metadata_columns.contains("chat_type") {
        "sm.chat_type"
    } else {
        "NULL"
    };
    let branch = if metadata_columns.contains("git_branch") {
        "sm.git_branch"
    } else {
        "NULL"
    };
    let preview_order = if message_columns.contains("sequence") {
        "pm.sequence"
    } else {
        "pm.rowid"
    };
    let preview_active = if message_columns.contains("active") {
        "AND (pm.active IS NULL OR pm.active != 0) "
    } else {
        ""
    };
    let preview = if has_messages && message_columns.contains("payload") {
        format!(
            "(SELECT json_extract(payload, '$.content') FROM messages pm              WHERE pm.session_id = ids.session_id AND json_valid(payload)              AND json_extract(payload, '$.role') = 'user'              {preview_active}ORDER BY {preview_order} LIMIT 1)"
        )
    } else if has_messages
        && message_columns.contains("role")
        && message_columns.contains("content")
    {
        format!(
            "(SELECT pm.content FROM messages pm WHERE pm.session_id = ids.session_id              AND pm.role = 'user' ORDER BY {preview_order} LIMIT 1)"
        )
    } else {
        "NULL".to_owned()
    };
    let message_stats = if has_messages {
        let timestamp = if message_columns.contains("timestamp") {
            "MAX(timestamp)"
        } else {
            "NULL"
        };
        let sequence = if message_columns.contains("sequence") {
            "MAX(sequence)"
        } else {
            "NULL"
        };
        // A rewound row (`active = 0`) no longer counts toward the live message total.
        let active_filter = if message_columns.contains("active") {
            "WHERE active IS NOT 0 "
        } else {
            ""
        };
        format!(
            "SELECT session_id, COUNT(*) AS actual_count, {timestamp} AS message_time, {sequence} AS message_sequence FROM messages {active_filter}GROUP BY session_id"
        )
    } else {
        "SELECT NULL AS session_id, 0 AS actual_count, NULL AS message_time, NULL AS message_sequence WHERE 0".to_owned()
    };
    let message_ids = "SELECT session_id FROM message_stats";
    let metadata_ids = if has_metadata {
        "SELECT session_id FROM session_metadata"
    } else {
        "SELECT session_id FROM message_stats WHERE 0"
    };
    let count_expr = "COALESCE(mc.actual_count, 0)";
    let last_msg = "mc.message_time";
    let sequence = "mc.message_sequence";
    // Every caller-supplied value is a bound parameter; only column expressions are spliced.
    let mut filter_sql = String::new();
    let mut bound: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        bound.push(value);
        format!("?{}", bound.len() + 4)
    };
    let message_total = format!("COALESCE({persisted_count}, {count_expr}, 0)");
    let token_total = format!("(COALESCE({input_tokens}, 0) + COALESCE({output_tokens}, 0))");
    let cost_total = format!("COALESCE({actual_cost}, {estimated_cost}, 0)");
    let tool_total = format!("COALESCE({tool_calls}, 0)");
    let newest = format!("COALESCE({last_msg}, {ended}, {started}, 0)");
    let started_total = format!("COALESCE({started}, 0)");
    for (expr, op, value) in [
        (&message_total, ">=", filters.min_messages),
        (&message_total, "<=", filters.max_messages),
        (&token_total, ">=", filters.min_tokens),
        (&token_total, "<=", filters.max_tokens),
        (&tool_total, ">=", filters.min_tool_calls),
        (&tool_total, "<=", filters.max_tool_calls),
    ] {
        if let Some(value) = value {
            let slot = bind(value.into());
            filter_sql.push_str(&format!(" AND {expr} {op} {slot}"));
        }
    }
    for (expr, op, value) in [
        (&cost_total, ">=", filters.min_cost),
        (&cost_total, "<=", filters.max_cost),
        (&newest, ">=", filters.newer_than),
        (&started_total, "<", filters.before),
        (&started_total, ">=", filters.after),
    ] {
        if let Some(value) = value {
            let slot = bind(value.into());
            filter_sql.push_str(&format!(" AND {expr} {op} {slot}"));
        }
    }
    for (expr, value) in [
        (&end_reason, &filters.end_reason),
        (&user_id, &filters.user),
        (&chat_id, &filters.chat_id),
        (&chat_type, &filters.chat_type),
    ] {
        if let Some(value) = value {
            let slot = bind(value.clone().into());
            filter_sql.push_str(&format!(" AND {expr} = {slot}"));
        }
    }
    for (expr, value) in [
        (&cwd, &filters.cwd),
        (&model, &filters.model),
        (&provider, &filters.provider),
        (&branch, &filters.branch),
    ] {
        if let Some(value) = value {
            let slot = bind(value.clone().into());
            filter_sql.push_str(&format!(
                " AND instr(lower(COALESCE({expr}, '')), lower({slot})) > 0"
            ));
        }
    }
    // A workspace matches when its (lowercased) path contains the needle; a basename match is a
    // special case of containment, so one substring test covers both.
    if let Some(needle) = workspace_filter {
        let slot = bind(needle.to_owned().into());
        filter_sql.push_str(&format!(
            " AND instr(lower(COALESCE({workspace}, '')), lower({slot})) > 0"
        ));
    }
    let metadata_join = if has_metadata {
        "LEFT JOIN session_metadata sm ON sm.session_id = ids.session_id"
    } else {
        ""
    };
    let messages_join = "LEFT JOIN message_stats mc ON mc.session_id = ids.session_id";
    let count_floor = if show_all || source_filter.is_some() {
        "0"
    } else {
        "1"
    };
    let include_archived = filters.include_archived;
    let include_hidden = filters.include_hidden;
    let sql = format!(
        "WITH message_stats AS ({message_stats}) \
         SELECT ids.session_id, {title}, {source}, COALESCE({persisted_count}, {count_expr}, 0), \
         COALESCE({last_msg}, {ended}, {started}, 0), COALESCE({pinned}, 0), {workspace}, {archived}, {hidden}, {preview} \
         FROM (SELECT session_id FROM ({message_ids}) UNION SELECT session_id FROM ({metadata_ids})) ids \
         {metadata_join} {messages_join} \
         WHERE (?2 OR COALESCE({source}, '') NOT IN ('cron','webhook','push','kanban','tool','oneshot','subagent')) \
         AND (?3 IS NULL OR COALESCE({source}, 'cli') = ?3) \
         AND (?4 IS NULL OR instr(lower(COALESCE({title}, '')), lower(?4)) > 0) \
         AND ({include_archived} OR COALESCE({archived}, 0) = 0 OR COALESCE({pinned}, 0) != 0) \
         AND ({include_hidden} OR COALESCE({hidden}, 0) = 0){filter_sql} \
         GROUP BY ids.session_id \
         HAVING COALESCE({persisted_count}, {count_expr}, 0) >= {count_floor} \
         ORDER BY COALESCE({last_msg}, {sequence}, {ended}, {started}, 0) DESC, ids.session_id ASC LIMIT ?1"
    );
    let mut statement = connection.prepare(&sql)?;
    let mut all_params: Vec<rusqlite::types::Value> = vec![
        i64::from(limit).into(),
        (show_all || source_filter.is_some()).into(),
        source_filter.map(str::to_owned).into(),
        title_filter.map(str::to_owned).into(),
    ];
    all_params.extend(bound);
    let rows = statement.query_map(rusqlite::params_from_iter(all_params), |row| {
        Ok(SessionListingEntry {
            session_id: row.get(0)?,
            title: row.get(1)?,
            source: row.get(2)?,
            message_count: row.get::<_, i64>(3)?.max(0) as u64,
            last_active: row.get(4)?,
            pinned: row.get::<_, i64>(5)? != 0,
            workspace: row.get(6)?,
            archived: row.get::<_, i64>(7)? != 0,
            hidden: row.get::<_, i64>(8)? != 0,
            preview: row.get(9)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(AdapterError::from)
}

/// Stored message payloads from sessions active within the last `days` days (`0` means all),
/// read-only. A missing store or `messages.payload` column yields an empty list.
pub fn message_payloads_since(root: &Path, days: u32) -> Result<Vec<String>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    message_payloads_from_db(&root.join("sessions.sqlite3"), days)
}

/// Stored message payloads from an explicit SQLite store active within the last `days` days.
pub fn message_payloads_from_db(db_path: &Path, days: u32) -> Result<Vec<String>, AdapterError> {
    match fs::symlink_metadata(db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    check_local_file(db_path, true)?;
    let connection = Connection::open_with_flags(
        resolve_parent(db_path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    if !has_table("messages")? {
        return Ok(Vec::new());
    }
    let mut columns = connection.prepare("PRAGMA table_info(messages)")?;
    let names = columns
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    if !names.contains("payload") {
        return Ok(Vec::new());
    }
    let cutoff = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
        - f64::from(days) * 86_400.0;
    let sql = if names.contains("timestamp") {
        "SELECT payload FROM messages WHERE ?1 = 0 OR timestamp IS NULL OR timestamp >= ?1"
    } else if has_table("session_metadata")? {
        "SELECT m.payload FROM messages m          JOIN session_metadata sm ON sm.session_id = m.session_id          WHERE ?1 = 0 OR COALESCE(sm.ended_at, sm.started_at, 0) >= ?1"
    } else {
        "SELECT payload FROM messages WHERE ?1 = 0"
    };
    let mut statement = connection.prepare(sql)?;
    statement
        .query_map(params![if days == 0 { 0.0 } else { cutoff }], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(AdapterError::from)
}

/// Message-level columns preserved from a Python snapshot. Every field is optional.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageMetadata {
    pub timestamp: Option<f64>,
    pub token_count: Option<i64>,
    pub finish_reason: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_content: Option<String>,
    /// JSON text exactly as stored by Python (validated to parse).
    pub reasoning_details: Option<String>,
    /// JSON array text exactly as stored by Python (Responses reasoning items).
    pub codex_reasoning_items: Option<String>,
    /// JSON array text exactly as stored by Python (Responses assistant message items).
    pub codex_message_items: Option<String>,
    /// JSON array text exactly as stored by Python (ordered Anthropic content blocks).
    pub anthropic_content_blocks: Option<String>,
}

/// Type tag of the private reasoning carrier an import stores on assistant messages.
pub const IMPORTED_REASONING_TYPE: &str = "hermes.imported_reasoning";

/// Columns added to the Rust `messages` table after the initial schema: (name, SQL type).
const EXTRA_MESSAGE_COLUMNS: [(&str, &str); 9] = [
    ("timestamp", "REAL"),
    ("token_count", "INTEGER"),
    ("finish_reason", "TEXT"),
    ("reasoning", "TEXT"),
    ("reasoning_content", "TEXT"),
    ("reasoning_details", "TEXT"),
    ("codex_reasoning_items", "TEXT"),
    ("codex_message_items", "TEXT"),
    ("anthropic_content_blocks", "TEXT"),
];

type ImportedSession = (
    SessionId,
    SessionMetadata,
    Vec<Message>,
    Vec<MessageMetadata>,
);

/// Columns added to `session_metadata` after the lineage slice: (name, SQL type).
const EXTRA_METADATA_COLUMNS: [(&str, &str); 62] = [
    ("source", "TEXT"),
    ("title", "TEXT"),
    ("model", "TEXT"),
    ("end_reason", "TEXT"),
    ("input_tokens", "INTEGER"),
    ("output_tokens", "INTEGER"),
    ("cache_read_tokens", "INTEGER"),
    ("cache_write_tokens", "INTEGER"),
    ("reasoning_tokens", "INTEGER"),
    ("estimated_cost_usd", "REAL"),
    ("actual_cost_usd", "REAL"),
    ("cost_status", "TEXT"),
    ("cost_source", "TEXT"),
    ("pricing_version", "TEXT"),
    ("billing_provider", "TEXT"),
    ("billing_base_url", "TEXT"),
    ("billing_mode", "TEXT"),
    ("api_call_count", "INTEGER"),
    ("cwd", "TEXT"),
    ("git_branch", "TEXT"),
    ("git_repo_root", "TEXT"),
    ("user_id", "TEXT"),
    ("session_key", "TEXT"),
    ("chat_id", "TEXT"),
    ("chat_type", "TEXT"),
    ("thread_id", "TEXT"),
    ("display_name", "TEXT"),
    ("origin_json", "TEXT"),
    ("message_count", "INTEGER"),
    ("tool_call_count", "INTEGER"),
    ("memory_snapshot", "TEXT"),
    ("system_prompt", "TEXT"),
    ("tool_names", "TEXT"),
    ("model_config", "TEXT"),
    ("archived", "INTEGER NOT NULL DEFAULT 0"),
    ("auto_archived", "INTEGER NOT NULL DEFAULT 0"),
    ("pinned", "INTEGER NOT NULL DEFAULT 0"),
    ("rewind_count", "INTEGER NOT NULL DEFAULT 0"),
    ("created_source", "TEXT"),
    ("expiry_finalized", "INTEGER NOT NULL DEFAULT 0"),
    ("runtime_revision", "INTEGER"),
    ("runtime_generation", "INTEGER"),
    ("git_metadata_generation", "INTEGER"),
    ("title_source", "TEXT"),
    ("last_activity_at", "REAL"),
    ("last_activity_description", "TEXT"),
    ("last_activity_provenance", "TEXT"),
    ("handoff_state", "TEXT"),
    ("handoff_platform", "TEXT"),
    ("handoff_error", "TEXT"),
    ("compression_failure_cooldown_until", "REAL"),
    ("compression_failure_error", "TEXT"),
    ("compression_fallback_streak", "INTEGER"),
    ("compression_ineffective_count", "INTEGER"),
    ("compression_recovery_deadline", "REAL"),
    ("compression_overload_streak", "INTEGER"),
    ("profile_name", "TEXT"),
    ("transport_profile", "TEXT"),
    ("hidden", "INTEGER NOT NULL DEFAULT 0"),
    ("last_read_at", "REAL"),
    ("transcript_revision", "INTEGER"),
    ("prompt_cache_clock", "TEXT"),
];

/// Read the pinned Python Hermes SQLite session format without opening it for writes.
/// Accept ordered text messages and fully completed adjacent tool-call batches.
pub fn read_python_session(source: &Path, id: &SessionId) -> Result<Vec<Message>, AdapterError> {
    let mut sessions = read_python_sessions(source, std::slice::from_ref(id))?;
    Ok(sessions.remove(0).1)
}

/// Read explicitly selected Python sessions through one coherent SQLite snapshot.
pub fn read_python_sessions(
    source: &Path,
    ids: &[SessionId],
) -> Result<Vec<(SessionId, Vec<Message>)>, AdapterError> {
    read_python_sessions_with_metadata(source, ids).map(|sessions| {
        sessions
            .into_iter()
            .map(|(id, _metadata, messages, _message_metadata)| (id, messages))
            .collect()
    })
}

fn read_python_sessions_with_metadata(
    source: &Path,
    ids: &[SessionId],
) -> Result<Vec<ImportedSession>, AdapterError> {
    if ids.is_empty() {
        return Err(io::Error::other("at least one Python session ID is required").into());
    }
    let mut selected = std::collections::HashSet::with_capacity(ids.len());
    if ids.iter().any(|id| !selected.insert(id.as_str())) {
        return Err(io::Error::other("duplicate Python session ID selected").into());
    }
    let source = resolved_snapshot_path(source)?;
    let metadata = fs::symlink_metadata(&source)?;
    if !metadata.is_file() {
        return Err(io::Error::other("Python snapshot must be a regular file").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other("Python snapshot cannot have hard links").into());
        }
    }
    let journal = sqlite_sidecar(&source, "-journal");
    if fs::symlink_metadata(&journal).is_ok() {
        return Err(io::Error::other(
            "Python source is not a standalone SQLite snapshot: -journal sidecar exists",
        )
        .into());
    }
    // A WAL-mode store can be read as a coherent snapshot only with its committed WAL frames.
    // Copy the main file and sidecars into an isolated temporary directory and read that copy,
    // so SQLite's WAL recovery never writes the user's source files or directory.
    let snapshot = prepare_python_snapshot(&source)?;
    let readable = snapshot.path();
    let mut connection = if snapshot.copied {
        Connection::open_with_flags(
            readable,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
    } else {
        let uri = immutable_sqlite_uri(readable)?;
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let columns = {
        let mut statement = transaction.prepare("PRAGMA table_info(messages)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>()?
    };
    for required in ["id", "session_id", "role", "content"] {
        if !columns.contains(required) {
            return Err(io::Error::other(format!(
                "unsupported Python snapshot schema: messages.{required} is missing"
            ))
            .into());
        }
    }
    let has_sessions: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sessions')",
        [],
        |row| row.get(0),
    )?;
    if !has_sessions {
        return Err(io::Error::other(
            "unsupported Python snapshot schema: sessions table is missing",
        )
        .into());
    }
    let session_columns = {
        let mut statement = transaction.prepare("PRAGMA table_info(sessions)")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>()?
    };
    if !session_columns.contains("id") {
        return Err(
            io::Error::other("unsupported Python snapshot schema: sessions.id is missing").into(),
        );
    }
    let select = |name: &str| {
        if session_columns.contains(name) {
            name.to_owned()
        } else {
            "NULL".to_owned()
        }
    };
    let selected_columns = PYTHON_SESSION_COLUMNS
        .map(|(name, _)| select(name))
        .join(", ");
    let session_sql = format!("SELECT {selected_columns} FROM sessions WHERE id = ?1");
    let mut session_rows = transaction.prepare(&session_sql)?;
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let raw = session_rows
            .query_row([id.as_str()], |row| {
                (0..PYTHON_SESSION_COLUMNS.len())
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect::<Result<Vec<_>, _>>()
            })
            .optional()?;
        let Some(raw) = raw else {
            return Err(
                io::Error::new(io::ErrorKind::NotFound, "Python session was not found").into(),
            );
        };
        selected.push((id.clone(), python_session_metadata(id, raw)?));
    }
    drop(session_rows);
    let tool_call_id = if columns.contains("tool_call_id") {
        "tool_call_id"
    } else {
        "NULL"
    };
    let tool_calls = if columns.contains("tool_calls") {
        "tool_calls"
    } else {
        "NULL"
    };
    let tool_name = if columns.contains("tool_name") {
        "tool_name"
    } else {
        "NULL"
    };
    let effect_disposition = if columns.contains("effect_disposition") {
        "effect_disposition"
    } else {
        "NULL"
    };
    let message_metadata_columns = EXTRA_MESSAGE_COLUMNS
        .map(
            |(name, _)| {
                if columns.contains(name) { name } else { "NULL" }
            },
        )
        .join(", ");
    // Python's live transcript excludes soft-deleted rows after /undo or /retry.
    let active_filter = if columns.contains("active") {
        " AND active = 1"
    } else {
        ""
    };
    let sql = format!(
        "SELECT id, role, content, {tool_call_id}, {tool_calls}, {tool_name}, {effect_disposition}, \
         {message_metadata_columns} \
         FROM messages WHERE session_id = ?1{active_filter} ORDER BY id"
    );
    let mut message_rows = transaction.prepare(&sql).map_err(|error| {
        io::Error::other(format!("unsupported Python snapshot schema: {error}"))
    })?;
    let mut imported = Vec::with_capacity(ids.len());
    for (id, metadata) in selected {
        let (messages, message_metadata) = read_python_session_messages(&mut message_rows, &id)?;
        imported.push((id, metadata, messages, message_metadata));
    }
    drop(message_rows);
    transaction.commit()?;
    Ok(imported)
}

#[derive(Clone, Copy)]
enum SessionColumn {
    Text,
    Real,
    Count,
    JsonObject,
    Flag,
}

/// Python `sessions` columns read for import, in selection order.
const PYTHON_SESSION_COLUMNS: [(&str, SessionColumn); 62] = [
    ("source", SessionColumn::Text),
    ("parent_session_id", SessionColumn::Text),
    ("started_at", SessionColumn::Real),
    ("ended_at", SessionColumn::Real),
    ("title", SessionColumn::Text),
    ("model", SessionColumn::Text),
    ("end_reason", SessionColumn::Text),
    ("input_tokens", SessionColumn::Count),
    ("output_tokens", SessionColumn::Count),
    ("cache_read_tokens", SessionColumn::Count),
    ("cache_write_tokens", SessionColumn::Count),
    ("reasoning_tokens", SessionColumn::Count),
    ("estimated_cost_usd", SessionColumn::Real),
    ("actual_cost_usd", SessionColumn::Real),
    ("cost_status", SessionColumn::Text),
    ("cost_source", SessionColumn::Text),
    ("pricing_version", SessionColumn::Text),
    ("billing_provider", SessionColumn::Text),
    ("billing_base_url", SessionColumn::Text),
    ("billing_mode", SessionColumn::Text),
    ("api_call_count", SessionColumn::Count),
    ("cwd", SessionColumn::Text),
    ("git_branch", SessionColumn::Text),
    ("git_repo_root", SessionColumn::Text),
    ("user_id", SessionColumn::Text),
    ("session_key", SessionColumn::Text),
    ("chat_id", SessionColumn::Text),
    ("chat_type", SessionColumn::Text),
    ("thread_id", SessionColumn::Text),
    ("display_name", SessionColumn::Text),
    ("origin_json", SessionColumn::Text),
    ("system_prompt", SessionColumn::Text),
    ("tool_names", SessionColumn::Text),
    ("model_config", SessionColumn::JsonObject),
    ("archived", SessionColumn::Flag),
    ("auto_archived", SessionColumn::Flag),
    ("pinned", SessionColumn::Flag),
    ("created_source", SessionColumn::Text),
    ("expiry_finalized", SessionColumn::Flag),
    ("runtime_revision", SessionColumn::Count),
    ("runtime_generation", SessionColumn::Count),
    ("git_metadata_generation", SessionColumn::Count),
    ("title_source", SessionColumn::Text),
    ("last_activity_at", SessionColumn::Real),
    ("last_activity_description", SessionColumn::Text),
    ("last_activity_provenance", SessionColumn::Text),
    ("handoff_state", SessionColumn::Text),
    ("handoff_platform", SessionColumn::Text),
    ("handoff_error", SessionColumn::Text),
    ("compression_failure_cooldown_until", SessionColumn::Real),
    ("compression_failure_error", SessionColumn::Text),
    ("compression_fallback_streak", SessionColumn::Count),
    ("compression_ineffective_count", SessionColumn::Count),
    ("compression_recovery_deadline", SessionColumn::Real),
    ("compression_overload_streak", SessionColumn::Count),
    ("profile_name", SessionColumn::Text),
    ("transport_profile", SessionColumn::Text),
    ("rewind_count", SessionColumn::Count),
    ("hidden", SessionColumn::Flag),
    ("last_read_at", SessionColumn::Real),
    ("transcript_revision", SessionColumn::Count),
    ("prompt_cache_clock", SessionColumn::Text),
];

fn python_session_metadata(
    id: &SessionId,
    raw: Vec<rusqlite::types::Value>,
) -> io::Result<SessionMetadata> {
    use rusqlite::types::Value;
    let bad = |column: &str, expected: &str| {
        io::Error::other(format!(
            "unsupported Python session metadata: session {:?} column {column} is not {expected}",
            id.as_str()
        ))
    };
    let mut text = std::collections::HashMap::new();
    let mut real = std::collections::HashMap::new();
    let mut count = std::collections::HashMap::new();
    let mut flags = std::collections::HashMap::new();
    for ((name, kind), value) in PYTHON_SESSION_COLUMNS.iter().zip(raw) {
        match (kind, value) {
            (_, Value::Null) => {}
            (SessionColumn::Text, Value::Text(value)) => {
                text.insert(*name, value);
            }
            (SessionColumn::JsonObject, Value::Text(value)) => {
                let parsed = serde_json::from_str::<serde_json::Value>(&value)
                    .map_err(|_| bad(name, "a JSON object"))?;
                if !parsed.is_object() {
                    return Err(bad(name, "a JSON object"));
                }
                text.insert(*name, value);
            }
            (SessionColumn::JsonObject, _) => return Err(bad(name, "a JSON object")),
            (SessionColumn::Text, _) => return Err(bad(name, "text")),
            (SessionColumn::Real, Value::Real(value)) if value.is_finite() => {
                real.insert(*name, value);
            }
            (SessionColumn::Real, Value::Integer(value)) => {
                real.insert(*name, value as f64);
            }
            (SessionColumn::Real, _) => return Err(bad(name, "a finite number")),
            (SessionColumn::Count, Value::Integer(value)) if value >= 0 => {
                count.insert(*name, value);
            }
            (SessionColumn::Count, _) => return Err(bad(name, "a non-negative integer")),
            (SessionColumn::Flag, Value::Integer(value)) if value == 0 || value == 1 => {
                flags.insert(*name, value != 0);
            }
            (SessionColumn::Flag, _) => return Err(bad(name, "0 or 1")),
        }
    }
    if let Some(origin) = text.get("origin_json")
        && serde_json::from_str::<serde_json::Value>(origin).is_err()
    {
        return Err(bad("origin_json", "valid JSON"));
    }
    let parent_session_id = text
        .remove("parent_session_id")
        .map(SessionId::try_from)
        .transpose()
        .map_err(|_| {
            io::Error::other("unsupported Python session metadata: invalid parent_session_id")
        })?;
    Ok(SessionMetadata {
        source: text.remove("source"),
        parent_session_id,
        started_at: real.remove("started_at"),
        ended_at: real.remove("ended_at"),
        title: text.remove("title"),
        model: text.remove("model"),
        end_reason: text.remove("end_reason"),
        input_tokens: count.remove("input_tokens"),
        output_tokens: count.remove("output_tokens"),
        cache_read_tokens: count.remove("cache_read_tokens"),
        cache_write_tokens: count.remove("cache_write_tokens"),
        reasoning_tokens: count.remove("reasoning_tokens"),
        estimated_cost_usd: real.remove("estimated_cost_usd"),
        actual_cost_usd: real.remove("actual_cost_usd"),
        cost_status: text.remove("cost_status"),
        cost_source: text.remove("cost_source"),
        pricing_version: text.remove("pricing_version"),
        billing_provider: text.remove("billing_provider"),
        billing_base_url: text.remove("billing_base_url"),
        billing_mode: text.remove("billing_mode"),
        api_call_count: count.remove("api_call_count"),
        cwd: text.remove("cwd"),
        git_branch: text.remove("git_branch"),
        git_repo_root: text.remove("git_repo_root"),
        user_id: text.remove("user_id"),
        session_key: text.remove("session_key"),
        chat_id: text.remove("chat_id"),
        chat_type: text.remove("chat_type"),
        thread_id: text.remove("thread_id"),
        display_name: text.remove("display_name"),
        origin_json: text.remove("origin_json"),
        system_prompt: text.remove("system_prompt"),
        tool_names: text.remove("tool_names"),
        model_config_json: text.remove("model_config"),
        archived: flags.get("archived").copied().unwrap_or(false),
        auto_archived: flags.get("auto_archived").copied().unwrap_or(false),
        pinned: flags.get("pinned").copied().unwrap_or(false),
        created_source: text.remove("created_source"),
        expiry_finalized: flags.get("expiry_finalized").copied().unwrap_or(false),
        runtime_revision: count.remove("runtime_revision"),
        runtime_generation: count.remove("runtime_generation"),
        git_metadata_generation: count.remove("git_metadata_generation"),
        title_source: text.remove("title_source"),
        last_activity_at: real.remove("last_activity_at"),
        last_activity_description: text.remove("last_activity_description"),
        last_activity_provenance: text.remove("last_activity_provenance"),
        handoff_state: text.remove("handoff_state"),
        handoff_platform: text.remove("handoff_platform"),
        handoff_error: text.remove("handoff_error"),
        compression_failure_cooldown_until: real.remove("compression_failure_cooldown_until"),
        compression_failure_error: text.remove("compression_failure_error"),
        compression_fallback_streak: count.remove("compression_fallback_streak"),
        compression_ineffective_count: count.remove("compression_ineffective_count"),
        compression_recovery_deadline: real.remove("compression_recovery_deadline"),
        compression_overload_streak: count.remove("compression_overload_streak"),
        profile_name: text.remove("profile_name"),
        transport_profile: text.remove("transport_profile"),
        rewind_count: count.remove("rewind_count"),
        hidden: flags.get("hidden").copied().unwrap_or(false),
        last_read_at: real.remove("last_read_at"),
        transcript_revision: count.remove("transcript_revision"),
        prompt_cache_clock: text.remove("prompt_cache_clock"),
    })
}

fn read_python_session_messages(
    statement: &mut rusqlite::Statement<'_>,
    id: &SessionId,
) -> Result<(Vec<Message>, Vec<MessageMetadata>), AdapterError> {
    let rows = statement.query_map([id.as_str()], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, rusqlite::types::Value>(1)?,
            row.get::<_, rusqlite::types::Value>(2)?,
            row.get::<_, rusqlite::types::Value>(3)?,
            row.get::<_, rusqlite::types::Value>(4)?,
            row.get::<_, rusqlite::types::Value>(5)?,
            row.get::<_, rusqlite::types::Value>(6)?,
            [
                row.get::<_, rusqlite::types::Value>(7)?,
                row.get::<_, rusqlite::types::Value>(8)?,
                row.get::<_, rusqlite::types::Value>(9)?,
                row.get::<_, rusqlite::types::Value>(10)?,
                row.get::<_, rusqlite::types::Value>(11)?,
                row.get::<_, rusqlite::types::Value>(12)?,
                row.get::<_, rusqlite::types::Value>(13)?,
                row.get::<_, rusqlite::types::Value>(14)?,
                row.get::<_, rusqlite::types::Value>(15)?,
            ],
        ))
    })?;
    let mut messages = Vec::new();
    let mut message_metadata = Vec::new();
    let mut pending: Option<HashMap<String, String>> = None;
    for row in rows {
        let (
            row_id,
            raw_role,
            raw_content,
            raw_call_id,
            raw_calls,
            raw_tool_name,
            raw_effect,
            raw_metadata,
        ) = row?;
        message_metadata.push(python_message_metadata(raw_metadata, row_id)?);
        let role = match raw_role {
            rusqlite::types::Value::Text(role) => role,
            _ => {
                return Err(io::Error::other(format!(
                    "unsupported Python message at row {row_id}: role is not text"
                ))
                .into());
            }
        };
        let tool_call_id = python_optional_text(raw_call_id, "tool_call_id", row_id)?;
        let tool_name = python_optional_text(raw_tool_name, "tool_name", row_id)?;
        let effect = python_effect_disposition(raw_effect, row_id)?;
        let calls = python_tool_calls(raw_calls, row_id)?;

        if let Some(outstanding) = pending.as_mut() {
            if role != "tool" {
                return Err(io::Error::other(format!(
                    "incomplete Python tool-call batch before row {row_id}: expected adjacent tool results"
                ))
                .into());
            }
            if calls.is_some() {
                return Err(io::Error::other(format!(
                    "malformed Python tool result at row {row_id}"
                ))
                .into());
            }
            let call_id = tool_call_id.ok_or_else(|| {
                io::Error::other(format!(
                    "orphaned Python tool result at row {row_id}: tool_call_id is missing"
                ))
            })?;
            let call_name = outstanding.remove(&call_id).ok_or_else(|| {
                io::Error::other(format!(
                    "orphaned or duplicate Python tool result at row {row_id}: unknown tool_call_id {call_id:?}"
                ))
            })?;
            if tool_name.as_deref().is_some_and(|name| name != call_name) {
                return Err(io::Error::other(format!(
                    "malformed Python tool result at row {row_id}: tool_name does not match its call"
                ))
                .into());
            }
            let content = python_text_content(raw_content, row_id)?;
            messages.push(Message::Tool {
                tool_call_id: call_id,
                content,
                effect_disposition: effect,
            });
            if outstanding.is_empty() {
                pending = None;
            }
            continue;
        }

        match role.as_str() {
            "user" => {
                if tool_call_id.is_some()
                    || tool_name.is_some()
                    || calls.is_some()
                    || effect.is_some()
                {
                    return Err(io::Error::other(format!(
                        "malformed Python user message at row {row_id}: unexpected tool fields"
                    ))
                    .into());
                }
                messages.push(Message::User {
                    content: python_text_content(raw_content, row_id)?,
                });
            }
            "assistant" => {
                if tool_call_id.is_some() || tool_name.is_some() || effect.is_some() {
                    return Err(io::Error::other(format!(
                        "malformed Python assistant message at row {row_id}: unexpected tool result fields"
                    ))
                    .into());
                }
                if let Some(calls) = calls {
                    let content = python_optional_message_content(raw_content, row_id)?;
                    let outstanding = calls
                        .iter()
                        .map(|call| (call.id.clone(), call.name.clone()))
                        .collect::<HashMap<_, _>>();
                    messages.push(Message::AssistantToolCalls {
                        calls,
                        content,
                        reasoning: message_metadata
                            .last()
                            .map(imported_reasoning)
                            .unwrap_or_default(),
                    });
                    pending = Some(outstanding);
                } else {
                    messages.push(Message::Assistant {
                        content: python_text_content(raw_content, row_id)?,
                        reasoning: message_metadata
                            .last()
                            .map(imported_reasoning)
                            .unwrap_or_default(),
                    });
                }
            }
            "tool" => {
                return Err(io::Error::other(format!(
                    "orphaned Python tool result at row {row_id}: no adjacent assistant tool-call batch"
                ))
                .into());
            }
            _ => {
                return Err(io::Error::other(format!(
                    "unsupported Python message role {role:?} at row {row_id}; supported roles are user, assistant, and completed tool results"
                ))
                .into());
            }
        }
    }
    if let Some(outstanding) = pending {
        return Err(io::Error::other(format!(
            "pending Python tool-call batch in {:?}: missing results for {} call(s)",
            id.as_str(),
            outstanding.len()
        ))
        .into());
    }
    if messages.is_empty() {
        return Err(io::Error::other("Python session has no messages to import").into());
    }
    Ok((messages, message_metadata))
}

fn python_message_metadata(
    raw: [rusqlite::types::Value; 9],
    row_id: i64,
) -> io::Result<MessageMetadata> {
    use rusqlite::types::Value;
    let [
        timestamp,
        token_count,
        finish_reason,
        reasoning,
        reasoning_content,
        reasoning_details,
        codex_reasoning_items,
        codex_message_items,
        anthropic_content_blocks,
    ] = raw;
    let timestamp = match timestamp {
        Value::Null => None,
        Value::Real(value) if value.is_finite() => Some(value),
        Value::Integer(value) => Some(value as f64),
        _ => {
            return Err(io::Error::other(format!(
                "malformed Python message at row {row_id}: timestamp is not a finite number"
            )));
        }
    };
    let token_count = match token_count {
        Value::Null => None,
        Value::Integer(value) if value >= 0 => Some(value),
        _ => {
            return Err(io::Error::other(format!(
                "malformed Python message at row {row_id}: token_count is not a non-negative integer"
            )));
        }
    };
    let reasoning_details = python_optional_text(reasoning_details, "reasoning_details", row_id)?;
    if let Some(details) = &reasoning_details
        && serde_json::from_str::<serde_json::Value>(details).is_err()
    {
        return Err(io::Error::other(format!(
            "malformed Python message at row {row_id}: reasoning_details is not valid JSON"
        )));
    }
    let codex_reasoning_items =
        python_optional_text(codex_reasoning_items, "codex_reasoning_items", row_id)?;
    let codex_message_items =
        python_optional_text(codex_message_items, "codex_message_items", row_id)?;
    let anthropic_content_blocks =
        python_optional_text(anthropic_content_blocks, "anthropic_content_blocks", row_id)?;
    for (field, value) in [
        ("codex_reasoning_items", &codex_reasoning_items),
        ("codex_message_items", &codex_message_items),
        ("anthropic_content_blocks", &anthropic_content_blocks),
    ] {
        if let Some(items) = value
            && !serde_json::from_str::<serde_json::Value>(items).is_ok_and(|v| v.is_array())
        {
            return Err(io::Error::other(format!(
                "malformed Python message at row {row_id}: {field} is not a JSON array"
            )));
        }
    }
    Ok(MessageMetadata {
        timestamp,
        token_count,
        finish_reason: python_optional_text(finish_reason, "finish_reason", row_id)?,
        reasoning: python_optional_text(reasoning, "reasoning", row_id)?,
        reasoning_content: python_optional_text(reasoning_content, "reasoning_content", row_id)?,
        reasoning_details,
        codex_reasoning_items,
        codex_message_items,
        anthropic_content_blocks,
    })
}

/// The replay carrier for an imported assistant turn: the Python reasoning columns
/// as one private item (`hermes.imported_reasoning`), followed by the stored Responses
/// reasoning items verbatim. Each model adapter picks what its wire reads.
fn imported_reasoning(meta: &MessageMetadata) -> Vec<serde_json::Value> {
    let mut items = Vec::new();
    let mut carrier = serde_json::Map::new();
    carrier.insert("type".into(), IMPORTED_REASONING_TYPE.into());
    for (key, value) in [
        ("reasoning", &meta.reasoning),
        ("reasoning_content", &meta.reasoning_content),
    ] {
        if let Some(text) = value {
            carrier.insert(key.into(), text.clone().into());
        }
    }
    if let Some(details) = meta
        .reasoning_details
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .filter(|value| !value.is_null())
    {
        carrier.insert("reasoning_details".into(), details);
    }
    for (key, value) in [
        ("codex_message_items", &meta.codex_message_items),
        ("anthropic_content_blocks", &meta.anthropic_content_blocks),
    ] {
        if let Some(parsed) = value
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|value| !value.is_null())
        {
            carrier.insert(key.into(), parsed);
        }
    }
    if carrier.len() > 1 {
        items.push(serde_json::Value::Object(carrier));
    }
    if let Some(Ok(serde_json::Value::Array(stored))) = meta
        .codex_reasoning_items
        .as_deref()
        .map(serde_json::from_str::<serde_json::Value>)
    {
        items.extend(stored.into_iter().filter(serde_json::Value::is_object));
    }
    items
}

/// Import several explicitly selected sessions atomically into one profile.
pub fn import_python_sessions(
    source: &Path,
    root: &Path,
    ids: &[SessionId],
) -> Result<Vec<(SessionId, usize)>, AdapterError> {
    import_python_sessions_impl(source, root, ids, true)
}

/// Import one Python session while retaining the single-session duplicate error.
pub fn import_python_session(
    source: &Path,
    root: &Path,
    id: &SessionId,
) -> Result<usize, AdapterError> {
    let mut imported = import_python_sessions_impl(source, root, std::slice::from_ref(id), false)?;
    Ok(imported.remove(0).1)
}

fn import_python_sessions_impl(
    source: &Path,
    root: &Path,
    ids: &[SessionId],
    include_duplicate_id: bool,
) -> Result<Vec<(SessionId, usize)>, AdapterError> {
    // Complete all source reads and validation before touching the destination profile.
    let sessions = read_python_sessions_with_metadata(source, ids)?;
    let (root, lock_dir) = prepare_profile_layout(root)?;

    // Acquire every selected session lease in one consistent order before the
    // SQLite write transaction. This excludes concurrent single-session opens.
    let mut lock_keys = ids
        .iter()
        .map(|id| (session_lock_name(id.as_str()), id.as_str().to_owned()))
        .collect::<Vec<_>>();
    lock_keys.sort_by(|left, right| left.0.cmp(&right.0));
    if lock_keys.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(io::Error::other("selected sessions have colliding lock keys").into());
    }
    let mut locks = Vec::with_capacity(lock_keys.len());
    for (lock_name, _session_id) in lock_keys {
        locks.push(acquire_lock_file(&lock_dir.join(lock_name))?);
    }

    let db_path = root.join("sessions.sqlite3");
    let mut connection = connect(&db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    for (id, _, _, _) in &sessions {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM started_tools WHERE session_id = ?1) \
             OR EXISTS(SELECT 1 FROM session_metadata WHERE session_id = ?1)",
            [id.as_str()],
            |row| row.get(0),
        )?;
        if exists {
            let message = if include_duplicate_id {
                format!("session ID already exists: {}", id.as_str())
            } else {
                "session ID already exists".to_owned()
            };
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, message).into());
        }
    }
    {
        let mut insert_metadata = transaction.prepare(
            "INSERT INTO session_metadata(session_id, source, parent_session_id, started_at, ended_at, \
             title, model, end_reason, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
             cost_status, cost_source, pricing_version, billing_provider, billing_base_url, \
             billing_mode, api_call_count, cwd, git_branch, git_repo_root, user_id, session_key, \
             chat_id, chat_type, thread_id, display_name, origin_json, message_count, \
             tool_call_count, system_prompt, tool_names, model_config, archived, auto_archived, pinned, \
             created_source, expiry_finalized, runtime_revision, runtime_generation, \
             git_metadata_generation, title_source, last_activity_at, last_activity_description, \
             last_activity_provenance, handoff_state, handoff_platform, handoff_error, \
             compression_failure_cooldown_until, compression_failure_error, \
             compression_fallback_streak, compression_ineffective_count, \
             compression_recovery_deadline, compression_overload_streak, profile_name, \
             transport_profile, rewind_count, hidden, last_read_at, \
             transcript_revision, prompt_cache_clock) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, \
             ?40, ?41, ?42, ?43, ?44, ?45, ?46, ?47, ?48, ?49, ?50, ?51, ?52, ?53, ?54, ?55, ?56, ?57, ?58, ?59, ?60, ?61, ?62, ?63, ?64, ?65)",
        )?;
        for (id, metadata, messages, _) in &sessions {
            let tool_calls: usize = messages
                .iter()
                .map(|message| match message {
                    Message::AssistantToolCalls { calls, .. } => calls.len(),
                    _ => 0,
                })
                .sum();
            insert_metadata.execute(params![
                id.as_str(),
                metadata.source.as_deref(),
                metadata.parent_session_id.as_ref().map(SessionId::as_str),
                metadata.started_at,
                metadata.ended_at,
                metadata.title.as_deref(),
                metadata.model.as_deref(),
                metadata.end_reason.as_deref(),
                metadata.input_tokens,
                metadata.output_tokens,
                metadata.cache_read_tokens,
                metadata.cache_write_tokens,
                metadata.reasoning_tokens,
                metadata.estimated_cost_usd,
                metadata.actual_cost_usd,
                metadata.cost_status.as_deref(),
                metadata.cost_source.as_deref(),
                metadata.pricing_version.as_deref(),
                metadata.billing_provider.as_deref(),
                metadata.billing_base_url.as_deref(),
                metadata.billing_mode.as_deref(),
                metadata.api_call_count,
                metadata.cwd.as_deref(),
                metadata.git_branch.as_deref(),
                metadata.git_repo_root.as_deref(),
                metadata.user_id.as_deref(),
                metadata.session_key.as_deref(),
                metadata.chat_id.as_deref(),
                metadata.chat_type.as_deref(),
                metadata.thread_id.as_deref(),
                metadata.display_name.as_deref(),
                metadata.origin_json.as_deref(),
                messages.len() as i64,
                tool_calls as i64,
                metadata.system_prompt.as_deref(),
                metadata.tool_names.as_deref(),
                metadata.model_config_json.as_deref(),
                metadata.archived,
                metadata.auto_archived,
                metadata.pinned,
                metadata.created_source.as_deref(),
                metadata.expiry_finalized,
                metadata.runtime_revision,
                metadata.runtime_generation,
                metadata.git_metadata_generation,
                metadata.title_source.as_deref(),
                metadata.last_activity_at,
                metadata.last_activity_description.as_deref(),
                metadata.last_activity_provenance.as_deref(),
                metadata.handoff_state.as_deref(),
                metadata.handoff_platform.as_deref(),
                metadata.handoff_error.as_deref(),
                metadata.compression_failure_cooldown_until,
                metadata.compression_failure_error.as_deref(),
                metadata.compression_fallback_streak,
                metadata.compression_ineffective_count,
                metadata.compression_recovery_deadline,
                metadata.compression_overload_streak,
                metadata.profile_name.as_deref(),
                metadata.transport_profile.as_deref(),
                metadata.rewind_count.unwrap_or(0),
                metadata.hidden,
                metadata.last_read_at,
                metadata.transcript_revision,
                metadata.prompt_cache_clock.as_deref(),
            ])?;
        }
    }
    {
        let mut insert = transaction.prepare(
            "INSERT INTO messages(session_id, payload, timestamp, token_count, finish_reason, \
             reasoning, reasoning_content, reasoning_details, codex_reasoning_items, \
             codex_message_items, anthropic_content_blocks) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for (id, _, messages, message_metadata) in &sessions {
            for (message, meta) in messages.iter().zip(message_metadata) {
                insert.execute(params![
                    id.as_str(),
                    serde_json::to_string(message)?,
                    meta.timestamp,
                    meta.token_count,
                    meta.finish_reason.as_deref(),
                    meta.reasoning.as_deref(),
                    meta.reasoning_content.as_deref(),
                    meta.reasoning_details.as_deref(),
                    meta.codex_reasoning_items.as_deref(),
                    meta.codex_message_items.as_deref(),
                    meta.anthropic_content_blocks.as_deref(),
                ])?;
            }
        }
    }
    transaction.commit()?;
    drop(locks);
    Ok(sessions
        .into_iter()
        .map(|(id, _, messages, _)| (id, messages.len()))
        .collect())
}

fn python_optional_text(
    value: rusqlite::types::Value,
    field: &str,
    row_id: i64,
) -> io::Result<Option<String>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        rusqlite::types::Value::Text(value) => Ok(Some(value)),
        _ => Err(io::Error::other(format!(
            "malformed Python message at row {row_id}: {field} is not text"
        ))),
    }
}

fn python_tool_calls(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<Vec<hermes_contracts::ToolCall>>> {
    let raw = match value {
        rusqlite::types::Value::Null => return Ok(None),
        rusqlite::types::Value::Text(value) => value,
        _ => {
            return Err(io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: tool_calls is not JSON text"
            )));
        }
    };
    if raw.trim().is_empty() || raw.trim() == "[]" {
        return Ok(None);
    }
    let entries = serde_json::from_str::<Vec<serde_json::Value>>(&raw).map_err(|error| {
        io::Error::other(format!(
            "malformed Python tool-call batch at row {row_id}: invalid tool_calls JSON: {error}"
        ))
    })?;
    if entries.is_empty() {
        return Ok(None);
    }
    if entries.len() > 256 {
        return Err(io::Error::other(format!(
            "malformed Python tool-call batch at row {row_id}: more than 256 calls"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    let mut calls = Vec::with_capacity(entries.len());
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: call id is missing"
                ))
            })?;
        if !seen.insert(id.to_owned()) {
            return Err(io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: duplicate call id {id:?}"
            )));
        }
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("function") {
            return Err(io::Error::other(format!(
                "unsupported Python tool-call type at row {row_id}"
            )));
        }
        let function = entry
            .get("function")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: function is missing"
                ))
            })?;
        let name = function
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: function name is missing"
                ))
            })?;
        let raw_arguments = function.get("arguments").cloned().ok_or_else(|| {
            io::Error::other(format!(
                "malformed Python tool-call batch at row {row_id}: function arguments are missing"
            ))
        })?;
        let arguments = match raw_arguments {
            serde_json::Value::String(raw) => serde_json::from_str(&raw).map_err(|error| {
                io::Error::other(format!(
                    "malformed Python tool-call batch at row {row_id}: invalid arguments JSON: {error}"
                ))
            })?,
            value => value,
        };
        calls.push(hermes_contracts::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        });
    }
    Ok(Some(calls))
}

fn python_effect_disposition(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<hermes_contracts::EffectDisposition>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        rusqlite::types::Value::Text(value) => {
            serde_json::from_value(serde_json::Value::String(value))
                .map(Some)
                .map_err(|error| {
                    io::Error::other(format!(
                        "unsupported Python effect disposition at row {row_id}: {error}"
                    ))
                })
        }
        _ => Err(io::Error::other(format!(
            "malformed Python message at row {row_id}: effect_disposition is not text"
        ))),
    }
}

fn python_text_content(value: rusqlite::types::Value, row_id: i64) -> io::Result<String> {
    match value {
        rusqlite::types::Value::Text(value) => decode_python_text_content(value, row_id),
        _ => Err(io::Error::other(format!(
            "unsupported Python message at row {row_id}: content is not text"
        ))),
    }
}

fn python_optional_message_content(
    value: rusqlite::types::Value,
    row_id: i64,
) -> io::Result<Option<String>> {
    match value {
        rusqlite::types::Value::Null => Ok(None),
        value => python_text_content(value, row_id).map(Some),
    }
}

fn resolved_snapshot_path(source: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        let parent = source
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let filename = source
            .file_name()
            .ok_or_else(|| io::Error::other("Python snapshot path must include a filename"))?;
        Ok(fs::canonicalize(parent)?.join(filename))
    }
    #[cfg(not(unix))]
    {
        Ok(source.to_path_buf())
    }
}

fn sqlite_sidecar(source: &Path, suffix: &str) -> PathBuf {
    let mut path = source.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// A private copy of a WAL-backed Python snapshot. Dropping it removes the copy and any
/// recovered SQLite sidecars; the original source files are only ever read.
struct PreparedPythonSnapshot {
    copied: bool,
    dir: Option<PathBuf>,
    path: PathBuf,
}

impl PreparedPythonSnapshot {
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PreparedPythonSnapshot {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn validate_python_sidecar(path: &Path, suffix: &str) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.nlink() != 1 {
                    return Err(io::Error::other(format!(
                        "Python snapshot sidecar {suffix} cannot have hard links"
                    )));
                }
            }
            Ok(true)
        }
        Ok(_) => Err(io::Error::other(format!(
            "Python snapshot sidecar {suffix} must be a regular file"
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unique_snapshot_dir() -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    let base = fs::canonicalize(&base).unwrap_or(base);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for _ in 0..128 {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "hermes-python-snapshot-{}-{nanos}-{serial}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other(
        "could not allocate a temporary Python snapshot directory",
    ))
}

fn prepare_python_snapshot(source: &Path) -> io::Result<PreparedPythonSnapshot> {
    let wal = sqlite_sidecar(source, "-wal");
    let shm = sqlite_sidecar(source, "-shm");
    let has_wal = validate_python_sidecar(&wal, "-wal")?;
    let has_shm = validate_python_sidecar(&shm, "-shm")?;
    if !has_wal && !has_shm {
        return Ok(PreparedPythonSnapshot {
            copied: false,
            dir: None,
            path: source.to_path_buf(),
        });
    }
    let dir = unique_snapshot_dir()?;
    let snapshot = PreparedPythonSnapshot {
        copied: true,
        dir: Some(dir.clone()),
        path: dir.join("snapshot.sqlite3"),
    };
    fs::copy(source, &snapshot.path)?;
    if has_wal {
        fs::copy(&wal, sqlite_sidecar(&snapshot.path, "-wal"))?;
    }
    if has_shm {
        fs::copy(&shm, sqlite_sidecar(&snapshot.path, "-shm"))?;
    }
    Ok(snapshot)
}

fn immutable_sqlite_uri(source: &Path) -> io::Result<String> {
    let path = if source.is_absolute() {
        source.to_path_buf()
    } else {
        std::env::current_dir()?.join(source)
    };
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path
        .to_str()
        .ok_or_else(|| io::Error::other("Python snapshot path is not valid Unicode"))?
        .replace('\\', "/")
        .into_bytes();
    let mut uri = String::from("file:");
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut uri, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

fn decode_python_text_content(content: String, row_id: i64) -> io::Result<String> {
    const PREFIX: &str = "\0json:";
    let Some(encoded) = content.strip_prefix(PREFIX) else {
        return Ok(content);
    };
    match serde_json::from_str::<serde_json::Value>(encoded) {
        Ok(serde_json::Value::String(text)) => Ok(text),
        Ok(_) => Err(io::Error::other(format!(
            "unsupported Python message at row {row_id}: structured content is outside this import slice"
        ))),
        // Match Python Hermes' fail-closed decoder: malformed sentinel-prefixed legacy text
        // remains a literal string, while valid structured JSON is refused above.
        Err(_) => Ok(content),
    }
}

const SESSION_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS messages (
    sequence INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_by_session
    ON messages(session_id, sequence);
CREATE TABLE IF NOT EXISTS compactions (
    sequence INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL,
    covered INTEGER NOT NULL,
    payload TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS compactions_by_session
    ON compactions(session_id, sequence);
CREATE TABLE IF NOT EXISTS compaction_guards (
    session_id TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS started_tools (
    session_id TEXT PRIMARY KEY NOT NULL,
    call_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS session_metadata (
    session_id TEXT PRIMARY KEY NOT NULL,
    source TEXT,
    parent_session_id TEXT,
    started_at REAL,
    ended_at REAL
);
CREATE TABLE IF NOT EXISTS session_model_usage (
    session_id TEXT NOT NULL,
    model TEXT NOT NULL,
    billing_provider TEXT NOT NULL DEFAULT '',
    billing_base_url TEXT NOT NULL DEFAULT '',
    billing_mode TEXT NOT NULL DEFAULT '',
    task TEXT NOT NULL DEFAULT '',
    api_call_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL NOT NULL DEFAULT 0,
    actual_cost_usd REAL NOT NULL DEFAULT 0,
    cost_status TEXT,
    cost_source TEXT,
    first_seen REAL,
    last_seen REAL,
    PRIMARY KEY (session_id, model, billing_provider, billing_base_url, billing_mode, task)
);
CREATE INDEX IF NOT EXISTS idx_session_model_usage_session ON session_model_usage(session_id);
CREATE INDEX IF NOT EXISTS idx_session_model_usage_model ON session_model_usage(model);";

pub(crate) fn initialize_session_schema(
    transaction: &rusqlite::Transaction<'_>,
) -> rusqlite::Result<()> {
    transaction.execute_batch(SESSION_SCHEMA)?;
    for (name, sql_type) in EXTRA_MESSAGE_COLUMNS {
        let present: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if !present {
            transaction.execute(
                &format!("ALTER TABLE messages ADD COLUMN {name} {sql_type}"),
                [],
            )?;
        }
    }
    let active_present: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'active')",
        [],
        |row| row.get(0),
    )?;
    if !active_present {
        // Soft-delete flag set by a rewind; rows stay for audit like upstream's `active = 0`.
        transaction.execute(
            "ALTER TABLE messages ADD COLUMN active INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    for (name, sql_type) in EXTRA_METADATA_COLUMNS {
        let present: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('session_metadata') WHERE name = ?1)",
            [name],
            |row| row.get(0),
        )?;
        if !present {
            transaction.execute(
                &format!("ALTER TABLE session_metadata ADD COLUMN {name} {sql_type}"),
                [],
            )?;
        }
    }
    seed_session_model_usage_once(transaction)?;
    Ok(())
}

/// Key marking the one-time v20-equivalent backfill of `session_model_usage` from sessions
/// that only carry aggregate counters (`_SESSION_MODEL_USAGE_V20_SEED_SQL`).
const SESSION_MODEL_USAGE_SEED_KEY: &str = "migration.session_model_usage_seed_v1";

fn seed_session_model_usage_once(transaction: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    transaction.execute(
        "CREATE TABLE IF NOT EXISTS state_meta (key TEXT PRIMARY KEY, value TEXT)",
        [],
    )?;
    let seeded: Option<String> = transaction
        .query_row(
            "SELECT value FROM state_meta WHERE key = ?1",
            [SESSION_MODEL_USAGE_SEED_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if seeded.is_some() {
        return Ok(());
    }
    let metadata_columns: std::collections::HashSet<String> = transaction
        .prepare("SELECT name FROM pragma_table_info('session_metadata')")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    let first_seen = if metadata_columns.contains("started_at") {
        "started_at"
    } else {
        "NULL"
    };
    let last_seen =
        if metadata_columns.contains("started_at") && metadata_columns.contains("ended_at") {
            "COALESCE(ended_at, started_at)"
        } else if metadata_columns.contains("started_at") {
            "started_at"
        } else {
            "NULL"
        };
    transaction.execute(
        &format!(
            "INSERT OR IGNORE INTO session_model_usage (\
                session_id, model, billing_provider, billing_base_url, billing_mode, \
                api_call_count, input_tokens, output_tokens, cache_read_tokens, \
                cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
                cost_status, cost_source, first_seen, last_seen) \
             SELECT session_id, COALESCE(model, 'unknown'), \
                    COALESCE(billing_provider, ''), COALESCE(billing_base_url, ''), \
                    COALESCE(billing_mode, ''), COALESCE(api_call_count, 0), \
                    COALESCE(input_tokens, 0), COALESCE(output_tokens, 0), \
                    COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0), \
                    COALESCE(reasoning_tokens, 0), COALESCE(estimated_cost_usd, 0), \
                    COALESCE(actual_cost_usd, 0), cost_status, cost_source, \
                    {first_seen}, {last_seen} \
             FROM session_metadata \
             WHERE COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) \
                   + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0) \
                   + COALESCE(reasoning_tokens, 0) > 0"
        ),
        [],
    )?;
    transaction.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, '1') \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SESSION_MODEL_USAGE_SEED_KEY],
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataRow {
    Absent,
    /// Only `session_id` and the pinned `system_prompt` are set (what `pin_system_prompt` stamps).
    StampOnly,
    Populated,
}

fn metadata_row_state(connection: &Connection, id: &str) -> Result<MetadataRow, AdapterError> {
    let columns: Vec<String> = connection
        .prepare("SELECT name FROM pragma_table_info('session_metadata')")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    if columns.is_empty() {
        return Ok(MetadataRow::Absent);
    }
    let bare = columns
        .iter()
        .filter(|name| !matches!(name.as_str(), "session_id" | "system_prompt" | "tool_names"))
        .filter_map(|name| {
            let quoted = quote_identifier(name);
            if name == "model_config" {
                // A freshly built session may stamp the refresh epoch before its metadata row is
                // opened; that alone still leaves the row bare enough for a new-session open.
                Some(format!(
                    "({quoted} IS NULL OR (json_valid({quoted}) AND NOT EXISTS (SELECT 1 FROM json_each({quoted}) WHERE key != 'prompt_refresh_epoch')))"
                ))
            } else if name == "session_id" || name == "system_prompt" || name == "tool_names" {
                None
            } else {
                Some(format!("({quoted} IS NULL OR {quoted} = 0)"))
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let bare = if bare.is_empty() {
        "1".to_owned()
    } else {
        bare
    };
    let row: Option<bool> = connection
        .query_row(
            &format!("SELECT {bare} FROM session_metadata WHERE session_id = ?1"),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match row {
        None => MetadataRow::Absent,
        Some(true) => MetadataRow::StampOnly,
        Some(false) => MetadataRow::Populated,
    })
}

fn prepare_profile_layout(root: &Path) -> io::Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(root)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(0o700);
            fs::set_permissions(root, permissions)?;
        }
    }
    let root = root.canonicalize()?;
    let lock_dir = root.join("locks");
    match fs::create_dir(&lock_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&lock_dir)?.permissions();
        if permissions.mode() & 0o077 != 0 {
            permissions.set_mode(0o700);
            fs::set_permissions(&lock_dir, permissions)?;
        }
    }
    if lock_dir.canonicalize()? != lock_dir || !lock_dir.is_dir() {
        return Err(io::Error::other("invalid session lock directory"));
    }
    Ok((root, lock_dir))
}

fn acquire_lock_file(lock_path: &Path) -> io::Result<File> {
    check_local_file(lock_path, true)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "session is in use",
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

impl SqliteSession {
    /// Whether any conversation messages have been persisted for this session.
    pub async fn has_messages(&self) -> Result<bool, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
                [id],
                |row| row.get(0),
            )?)
        })
        .await?
    }

    /// Find a different session that already owns this exact title.
    pub async fn title_owner(&self, title: String) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            Ok(connection
                .query_row(
                    "SELECT session_id FROM session_metadata WHERE title = ?1 AND session_id != ?2 LIMIT 1",
                    rusqlite::params![title, id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?
    }

    /// Find any session that owns this exact title, including the current session.
    pub async fn any_title_owner(&self, title: String) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            Ok(connection
                .query_row(
                    "SELECT session_id FROM session_metadata WHERE title = ?1 LIMIT 1",
                    [title],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?
    }

    pub async fn open(root: PathBuf, id: SessionId, resume: bool) -> Result<Self, AdapterError> {
        tokio::task::spawn_blocking(move || {
            let (root, lock_dir) = prepare_profile_layout(&root)?;
            let db_path = root.join("sessions.sqlite3");
            let lock_name = session_lock_name(id.as_str());
            let lock_path = lock_dir.join(lock_name);
            let lock = acquire_lock_file(&lock_path)?;
            let mut connection = connect(&db_path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            initialize_session_schema(&transaction)?;
            transaction.commit()?;
            let has_messages: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE session_id = ?1)",
                [id.as_str()],
                |row| row.get(0),
            )?;
            let metadata = metadata_row_state(&connection, id.as_str())?;
            // Upstream `get_session` (hermes_state.py:329-331) returns any session row, so a
            // resume accepts a metadata-only one. A new
            // session may only reuse the bare row `pin_system_prompt` stamps just before the
            // open: any other metadata (title, archive/pin flags, counters, ...) belongs to an
            // existing session and its ID is taken (`create_exclusive` -> SessionExists).
            let exists = has_messages || metadata != MetadataRow::Absent;
            if resume && !exists {
                return Err(SessionNotFound.into());
            }
            if !resume && (has_messages || metadata == MetadataRow::Populated) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "session ID already exists",
                )
                .into());
            }

            Ok(Self {
                id,
                db_path,
                lock: Arc::new(lock),
            })
        })
        .await?
    }
}

/// Session metadata used by `/save` and Markdown/QMD exports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionExportMetadata {
    pub title: Option<String>,
    pub source: Option<String>,
    pub parent_session_id: Option<String>,
    pub model: Option<String>,
    pub model_config: Option<String>,
    pub provider: Option<String>,
    pub billing_base_url: Option<String>,
    pub billing_mode: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub git_repo_root: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub last_active: Option<f64>,
    pub end_reason: Option<String>,
    pub archived: bool,
    pub auto_archived: bool,
    pub pinned: bool,
    pub rewind_count: u64,
    pub message_count: u64,
    pub tool_call_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub api_call_count: u64,
    pub estimated_cost_usd: Option<f64>,
    pub actual_cost_usd: Option<f64>,
    pub cost_status: Option<String>,
    pub cost_source: Option<String>,
    pub pricing_version: Option<String>,
    pub system_prompt: Option<String>,
}

pub async fn session_export_metadata(
    root: PathBuf,
    id: SessionId,
) -> Result<Option<SessionExportMetadata>, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let db_path = root.join("sessions.sqlite3");
        if !db_path.is_file() {
            return Ok(None);
        }
        let connection = connect_existing(&db_path)?;
        let row = connection
            .query_row(
                "SELECT title, source, parent_session_id, model, model_config, billing_provider, \
                 billing_base_url, billing_mode, cwd, git_branch, git_repo_root, started_at, ended_at, \
                 (SELECT MAX(timestamp) FROM messages WHERE session_id = ?1), end_reason, \
                 COALESCE(archived, 0), COALESCE(auto_archived, 0), COALESCE(pinned, 0), \
                 COALESCE(rewind_count, 0), COALESCE(message_count, 0), COALESCE(tool_call_count, 0), \
                 COALESCE(input_tokens, 0), COALESCE(output_tokens, 0), \
                 COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0), \
                 COALESCE(reasoning_tokens, 0), COALESCE(api_call_count, 0), \
                 estimated_cost_usd, actual_cost_usd, cost_status, cost_source, pricing_version, \
                 system_prompt \
                 FROM session_metadata WHERE session_id = ?1",
                [id.as_str()],
                |row| {
                    Ok(SessionExportMetadata {
                        title: row.get(0)?,
                        source: row.get(1)?,
                        parent_session_id: row.get(2)?,
                        model: row.get(3)?,
                        model_config: row.get(4)?,
                        provider: row.get(5)?,
                        billing_base_url: row.get(6)?,
                        billing_mode: row.get(7)?,
                        cwd: row.get(8)?,
                        git_branch: row.get(9)?,
                        git_repo_root: row.get(10)?,
                        started_at: row.get(11)?,
                        ended_at: row.get(12)?,
                        last_active: row.get(13)?,
                        end_reason: row.get(14)?,
                        archived: row.get::<_, i64>(15)? != 0,
                        auto_archived: row.get::<_, i64>(16)? != 0,
                        pinned: row.get::<_, i64>(17)? != 0,
                        rewind_count: row.get::<_, i64>(18)?.max(0) as u64,
                        message_count: row.get::<_, i64>(19)?.max(0) as u64,
                        tool_call_count: row.get::<_, i64>(20)?.max(0) as u64,
                        input_tokens: row.get::<_, i64>(21)?.max(0) as u64,
                        output_tokens: row.get::<_, i64>(22)?.max(0) as u64,
                        cache_read_tokens: row.get::<_, i64>(23)?.max(0) as u64,
                        cache_write_tokens: row.get::<_, i64>(24)?.max(0) as u64,
                        reasoning_tokens: row.get::<_, i64>(25)?.max(0) as u64,
                        api_call_count: row.get::<_, i64>(26)?.max(0) as u64,
                        estimated_cost_usd: row.get(27)?,
                        actual_cost_usd: row.get(28)?,
                        cost_status: row.get(29)?,
                        cost_source: row.get(30)?,
                        pricing_version: row.get(31)?,
                        system_prompt: row.get(32)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    })
    .await?
}

/// One active stored message row for `/save` (id, timestamp and raw payload).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionExportMessage {
    pub sequence: i64,
    pub timestamp: Option<f64>,
    pub payload: String,
}

/// Every active message row of a session in storage order, handshake-free read-only.
pub async fn session_export_messages(
    root: PathBuf,
    id: SessionId,
) -> Result<Vec<SessionExportMessage>, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let db_path = root.join("sessions.sqlite3");
        if !db_path.is_file() {
            return Ok(Vec::new());
        }
        let connection = connect_existing(&db_path)?;
        let has_active: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'active')",
            [],
            |row| row.get(0),
        )?;
        let has_timestamp: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('messages') WHERE name = 'timestamp')",
            [],
            |row| row.get(0),
        )?;
        let timestamp = if has_timestamp { "timestamp" } else { "NULL" };
        let active = if has_active { " AND active = 1" } else { "" };
        let sql = format!(
            "SELECT sequence, {timestamp}, payload FROM messages WHERE session_id = ?1{active} ORDER BY sequence"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map([id.as_str()], |row| {
            Ok(SessionExportMessage {
                sequence: row.get(0)?,
                timestamp: row.get(1)?,
                payload: row.get(2)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(AdapterError::from)
    })
    .await?
}

/// The system prompt persisted for a session, if any. An empty stored prompt counts as
/// absent, like upstream, so the caller rebuilds it.
pub async fn stored_system_prompt(
    root: PathBuf,
    id: SessionId,
) -> Result<Option<String>, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT system_prompt FROM session_metadata WHERE session_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        transaction.commit()?;
        Ok(stored.filter(|prompt| !prompt.is_empty()))
    })
    .await?
}

/// Replace a session's stored system prompt unconditionally (a stale-runtime rebuild), creating
/// its bare metadata row when needed.
pub async fn replace_stored_system_prompt(
    root: PathBuf,
    id: SessionId,
    prompt: String,
) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        transaction.execute(
            "UPDATE session_metadata SET system_prompt = ?2 WHERE session_id = ?1",
            params![id.as_str(), prompt],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

/// The persisted `tools[]` freeze pin for a session, or `None` when absent/unusable.
pub async fn stored_session_tool_pin(
    root: PathBuf,
    id: SessionId,
) -> Result<Option<serde_json::Value>, AdapterError> {
    tokio::task::spawn_blocking(move || stored_tool_pin(&root, id.as_str())).await?
}

/// Persist a session's `tools[]` freeze pin.
pub async fn pin_session_tool_pin(
    root: PathBuf,
    id: SessionId,
    pin: serde_json::Value,
) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || write_tool_pin(&root, id.as_str(), &pin)).await?
}

/// Record an imported session's provenance and workspace: `source` and `cwd` on the metadata
/// row created when its messages were appended. A missing row is left alone.
/// Stamp a delegated child session with its durable lineage markers: source `subagent`,
/// `parent_session_id`, and the `_delegate_from` / `_subagent_id` keys upstream stores in
/// `model_config` (which compression continuations copy forward).
pub async fn set_delegation_lineage(
    root: PathBuf,
    id: SessionId,
    parent_session_id: &str,
    subagent_id: &str,
    model: Option<&str>,
    provider: Option<&str>,
) -> Result<(), AdapterError> {
    let parent = parent_session_id.to_owned();
    let subagent = subagent_id.to_owned();
    let model = model.map(str::to_owned);
    let provider = provider.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id, started_at) VALUES (?1, strftime('%s','now')) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        let stored: Option<String> = transaction.query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )?;
        let mut config = match stored.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()) {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        config.insert("_delegate_from".to_owned(), serde_json::Value::String(parent.clone()));
        config.insert("_subagent_id".to_owned(), serde_json::Value::String(subagent));
        let config_text = serde_json::Value::Object(config).to_string();
        transaction.execute(
            "UPDATE session_metadata SET source = 'subagent', parent_session_id = ?2, \
             model = COALESCE(?3, model), billing_provider = COALESCE(?4, billing_provider), \
             created_source = COALESCE(created_source, 'subagent'), model_config = ?5, \
             started_at = COALESCE(started_at, strftime('%s','now')) WHERE session_id = ?1",
            params![id.as_str(), parent, model, provider, config_text],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

pub async fn set_session_identity(
    root: PathBuf,
    id: SessionId,
    source: &str,
    cwd: Option<&str>,
) -> Result<(), AdapterError> {
    let source = source.to_owned();
    let cwd = cwd.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let connection = connect(&root.join("sessions.sqlite3"))?;
        connection.execute(
            "UPDATE session_metadata SET source = ?2, cwd = ?3 WHERE session_id = ?1",
            params![id.as_str(), source, cwd],
        )?;
        Ok(())
    })
    .await?
}

/// Point-read one `state_meta` key from the profile session store. Returns `None` when the
/// store, table, or key is absent (never creates a database).
pub fn state_meta_get(root: &Path, key: &str) -> Result<Option<String>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let path = root.join("sessions.sqlite3");
    if !path.is_file() {
        return Ok(None);
    }
    let connection = connect_existing(&path)?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            "SELECT value FROM state_meta WHERE key = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

/// Write one `state_meta` key/value row (creating the table/database when needed).
pub async fn state_meta_set(root: PathBuf, key: String, value: String) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || state_meta::state_meta_set_sync(&root, &key, &value))
        .await?
}

/// Set a session's title, creating its metadata row when the live draft has not persisted one
/// yet (upstream `session.title` persists an explicit title immediately). Returns the id of a
/// different session that already holds the title, if any.
pub async fn set_session_title(
    root: PathBuf,
    id: SessionId,
    title: &str,
) -> Result<Option<String>, AdapterError> {
    let title = title.trim().to_owned();
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        let owner: Option<String> = transaction
            .query_row(
                "SELECT session_id FROM session_metadata WHERE title = ?1 AND session_id != ?2 LIMIT 1",
                params![title, id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some() {
            transaction.commit()?;
            return Ok(owner);
        }
        transaction.execute(
            "INSERT INTO session_metadata(session_id, title) VALUES (?1, ?2) \
             ON CONFLICT(session_id) DO UPDATE SET title = excluded.title",
            params![id.as_str(), title],
        )?;
        transaction.commit()?;
        Ok(None)
    })
    .await?
}

/// Update the durable archive flag on a session + its compression lineage (`archived = flag`).
pub async fn set_session_archived(
    root: PathBuf,
    id: SessionId,
    archived: bool,
) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        transaction.execute(
            "UPDATE session_metadata SET archived = ?2, auto_archived = 0 WHERE session_id = ?1",
            params![id.as_str(), if archived { 1 } else { 0 }],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

/// Update the durable hidden flag on a session + its compression lineage.
pub async fn set_session_hidden(
    root: PathBuf,
    id: SessionId,
    hidden: bool,
) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        transaction.execute(
            "UPDATE session_metadata SET hidden = ?2 WHERE session_id = ?1",
            params![id.as_str(), if hidden { 1 } else { 0 }],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

/// Re-home a stored session's working directory and clear stale git identity, matching
/// upstream `session.workspace.move`. A missing metadata row is left absent.
pub async fn set_session_cwd(root: PathBuf, id: SessionId, cwd: &str) -> Result<(), AdapterError> {
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "UPDATE session_metadata SET cwd = ?2, git_branch = NULL, git_repo_root = NULL \
             WHERE session_id = ?1",
            params![id.as_str(), cwd],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

/// One seeded session written immediately (branch or create-time seed).
#[derive(Clone, Debug)]
pub struct SeedSession {
    pub id: SessionId,
    pub source: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub parent_session_id: Option<String>,
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
}

/// Persist a seeded (branch or create-time) session immediately: metadata, lineage
/// marker, pinned prompt, title and copied messages in one transaction. Returns the
/// final (possibly deduplicated) title.
pub async fn seed_session(
    root: PathBuf,
    seed: SeedSession,
) -> Result<Option<String>, AdapterError> {
    let SeedSession {
        id,
        source,
        cwd,
        title,
        model,
        provider,
        parent_session_id,
        system_prompt,
        messages,
    } = seed;
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        let final_title = if let Some(base) = title.filter(|title| !title.trim().is_empty()) {
            let base = base.trim().to_owned();
            let mut candidate = base.clone();
            let mut suffix = 1_u32;
            loop {
                let exists: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE title = ?1 AND session_id != ?2)",
                    params![candidate, id.as_str()],
                    |row| row.get(0),
                )?;
                if !exists {
                    break Some(candidate);
                }
                suffix += 1;
                candidate = format!("{base} #{suffix}");
            }
        } else {
            None
        };
        let model_config = parent_session_id
            .as_ref()
            .map(|parent| serde_json::json!({"_branched_from": parent}).to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        transaction.execute(
            "INSERT INTO session_metadata(session_id, source, parent_session_id, started_at, cwd, \
             title, model, billing_provider, model_config, system_prompt, message_count, tool_call_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0)",
            params![
                id.as_str(),
                source,
                parent_session_id,
                now,
                cwd,
                final_title,
                model,
                provider,
                model_config,
                system_prompt,
            ],
        )?;
        let appended = messages.len() as u64;
        let calls = tool_call_total(&messages) as u64;
        if !messages.is_empty() {
            let mut insert = transaction
                .prepare("INSERT INTO messages(session_id, payload, timestamp) VALUES (?1, ?2, ?3)")?;
            for message in &messages {
                insert.execute(params![id.as_str(), serde_json::to_string(message)?, now])?;
            }
            bump_session_counters(&transaction, id.as_str(), count(appended), count(calls))?;
        }
        transaction.commit()?;
        Ok(final_title)
    })
    .await?
}

/// Every non-empty stored system prompt, read-only: `(session_id, prompt)`. A missing store or
/// metadata table yields an empty list instead of creating anything.
pub fn stored_prompts(root: &Path) -> Result<Vec<(String, String)>, AdapterError> {
    let root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let db_path = root.join("sessions.sqlite3");
    match fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(io::Error::other("profile session database must be a regular file").into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    check_local_file(&db_path, true)?;
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let has_metadata: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
        [],
        |row| row.get(0),
    )?;
    if !has_metadata {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT session_id, system_prompt FROM session_metadata          WHERE system_prompt IS NOT NULL AND TRIM(system_prompt) != '' ORDER BY session_id",
    )?;
    statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(AdapterError::from)
}

/// Clear stored system prompts for every session (or one session); returns the rows changed.
pub fn clear_stored_prompts(root: &Path, session_id: Option<&str>) -> Result<u64, AdapterError> {
    let db_path = root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(0);
    }
    let connection = connect(&db_path)?;
    let changed = match session_id {
        Some(id) => connection.execute(
            "UPDATE session_metadata SET system_prompt = NULL \
             WHERE session_id = ?1 AND system_prompt IS NOT NULL",
            [id],
        )?,
        None => connection.execute(
            "UPDATE session_metadata SET system_prompt = NULL WHERE system_prompt IS NOT NULL",
            [],
        )?,
    };
    Ok(changed as u64)
}

/// Clear a session's stored system prompt so its next turn rebuilds one. Returns whether a row
/// changed.
pub async fn clear_session_system_prompt(
    root: PathBuf,
    id: SessionId,
) -> Result<bool, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let connection = connect(&root.join("sessions.sqlite3"))?;
        let changed = connection.execute(
            "UPDATE session_metadata SET system_prompt = NULL              WHERE session_id = ?1 AND system_prompt IS NOT NULL",
            [id.as_str()],
        )?;
        Ok(changed > 0)
    })
    .await?
}

/// The memory snapshot an older build pinned to a session, if any. New sessions persist the
/// whole system prompt instead; this keeps rows written before that resumable.
pub async fn legacy_memory_snapshot(
    root: PathBuf,
    id: SessionId,
) -> Result<Option<String>, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT memory_snapshot FROM session_metadata WHERE session_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        transaction.commit()?;
        Ok(stored)
    })
    .await?
}

/// Persist the assembled system prompt for a session. The first non-empty prompt wins; later
/// calls return the stored text, so concurrent first turns agree on one prefix.
pub async fn pin_system_prompt(
    root: PathBuf,
    id: SessionId,
    fresh: String,
) -> Result<String, AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        let stored: Option<String> = transaction.query_row(
            "SELECT system_prompt FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )?;
        let pinned = match stored.filter(|prompt| !prompt.is_empty()) {
            Some(stored) => stored,
            None => {
                transaction.execute(
                    "UPDATE session_metadata SET system_prompt = ?2 WHERE session_id = ?1",
                    params![id.as_str(), fresh],
                )?;
                fresh
            }
        };
        transaction.commit()?;
        Ok(pinned)
    })
    .await?
}

/// The route a session runs on, recorded after a `/model` switch.
pub struct SessionRoute {
    pub model: String,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_mode: Option<String>,
}

/// `record_auxiliary_usage` for a session this process does not hold open (a background review
/// fork records on its parent while the parent's handle owns the session lock): one
/// `session_model_usage` delta under `task`, the session's own counters and route untouched.
pub async fn record_auxiliary_usage(
    root: PathBuf,
    id: SessionId,
    task: String,
    record: UsageRecord,
) -> Result<(), AdapterError> {
    if task.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut record = record;
        // Upstream's auxiliary recorder takes no billing mode.
        record.billing_mode = None;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        record_model_usage(&transaction, id.as_str(), &task, &record, 1)?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

/// `_persist_model_switch_to_session`: write the session row's `model` column and the route
/// in both `model_config` shapes (nested `gateway_runtime` and top-level). Absent values delete
/// stale keys. Credentials are never stored.
pub async fn set_session_route(
    root: PathBuf,
    id: SessionId,
    route: SessionRoute,
) -> Result<(), AdapterError> {
    tokio::task::spawn_blocking(move || {
        let (root, _) = prepare_profile_layout(&root)?;
        let mut connection = connect(&root.join("sessions.sqlite3"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        initialize_session_schema(&transaction)?;
        transaction.execute(
            "INSERT INTO session_metadata(session_id) VALUES (?1) \
             ON CONFLICT(session_id) DO NOTHING",
            [id.as_str()],
        )?;
        let stored: Option<String> = transaction.query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )?;
        let mut config =
            match stored.and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()) {
                Some(serde_json::Value::Object(map)) => map,
                _ => serde_json::Map::new(),
            };
        let mut runtime = match config.remove("gateway_runtime") {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        let fields = [
            ("provider", route.provider.clone()),
            ("base_url", route.base_url.clone()),
            ("api_mode", route.api_mode.clone()),
        ];
        for (key, value) in fields {
            match value {
                Some(value) => {
                    config.insert(key.to_owned(), value.clone().into());
                    runtime.insert(key.to_owned(), value.into());
                }
                None => {
                    config.remove(key);
                    runtime.remove(key);
                }
            }
        }
        runtime.insert("model".to_owned(), route.model.clone().into());
        config.insert("gateway_runtime".to_owned(), runtime.into());
        transaction.execute(
            "UPDATE session_metadata SET model = ?2, model_config = ?3 WHERE session_id = ?1",
            params![
                id.as_str(),
                route.model,
                serde_json::Value::Object(config).to_string()
            ],
        )?;
        transaction.commit()?;
        Ok(())
    })
    .await?
}

fn session_lock_name(spelling: &str) -> String {
    // Keep existing UUID locks compatible with the original fixture build.
    if uuid::Uuid::parse_str(spelling).is_ok_and(|id| id.to_string() == spelling) {
        spelling.to_owned()
    } else {
        hex::encode(Sha256::digest(spelling))
    }
}

fn check_local_file(path: &Path, _forbid_hard_links: bool) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Err(io::Error::other(
                    "database and lock files must be local regular files",
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::Error::other(
                        "database and lock files cannot be reparse points",
                    ));
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if _forbid_hard_links && metadata.nlink() != 1 {
                    return Err(io::Error::other(format!(
                        "database and lock files cannot have hard links: {}",
                        path.display()
                    )));
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Tighten the profile store to `0600` before SQLite opens it. SQLite's Unix VFS creates the
/// `-wal`/`-shm` sidecars with the database's mode, so pre-seeding the main file is enough.
#[cfg(unix)]
fn ensure_private_database(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    match fs::metadata(path) {
        Ok(metadata) => {
            let mut permissions = metadata.permissions();
            if permissions.mode() & 0o077 != 0 {
                permissions.set_mode(0o600);
                fs::set_permissions(path, permissions)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
            drop(file);
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// SQLITE_OPEN_NOFOLLOW rejects a symlink in any path component, so resolve the directory
/// (macOS `/var` -> `/private/var`, a symlinked home) and keep the refusal for the file itself.
fn resolve_parent(path: &Path) -> PathBuf {
    match (path.parent().map(fs::canonicalize), path.file_name()) {
        (Some(Ok(directory)), Some(name)) => directory.join(name),
        _ => path.to_path_buf(),
    }
}

/// `VACUUM INTO` a new owner-only file. SQLite accepts an existing empty target, so the file is
/// created `0600` first instead of inheriting the process umask.
fn vacuum_into_private(connection: &Connection, target: &Path) -> Result<(), AdapterError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(options.open(target)?);
    if let Err(error) = connection.execute("VACUUM INTO ?1", [target.to_string_lossy().as_ref()]) {
        let _ = fs::remove_file(target);
        return Err(error.into());
    }
    Ok(())
}

/// Open an existing store read-only for reports and exports: never creates the file, never
/// changes its mode, and refuses to follow a symlink.
pub(crate) fn connect_existing(path: &Path) -> Result<Connection, AdapterError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("database path must name a file"))?;
    check_local_file(path, true)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        check_local_file(&path.with_file_name(format!("{file_name}{suffix}")), false)?;
    }
    let connection = Connection::open_with_flags(
        resolve_parent(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

/// Open (creating if needed) a profile store and tighten it to owner-only.
pub(crate) fn connect(path: &Path) -> Result<Connection, AdapterError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("database path must name a file"))?;
    check_local_file(path, true)?;
    for suffix in ["-journal", "-wal", "-shm"] {
        check_local_file(&path.with_file_name(format!("{file_name}{suffix}")), false)?;
    }
    #[cfg(unix)]
    ensure_private_database(path)?;
    let connection = Connection::open_with_flags(
        resolve_parent(path),
        OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

#[async_trait]
impl Session for SqliteSession {
    fn id(&self) -> &SessionId {
        &self.id
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let mut statement = connection.prepare(
                "SELECT payload FROM messages WHERE session_id = ?1 AND active = 1 \
                 ORDER BY sequence",
            )?;
            let rows = statement.query_map([id], |row| row.get::<_, String>(0))?;
            rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
        })
        .await?
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.write_messages(messages, None).await
    }

    async fn compaction(&self) -> Result<Option<Compaction>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let row = connection
                .query_row(
                    "SELECT covered, payload FROM compactions WHERE session_id = ?1 \
                     ORDER BY sequence DESC LIMIT 1",
                    [id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            row.map(|(covered, payload)| {
                Ok(Compaction {
                    covered: usize::try_from(covered)?,
                    messages: serde_json::from_str(&payload)?,
                })
            })
            .transpose()
        })
        .await?
    }

    async fn replace_system_prompt(
        &mut self,
        prompt: &str,
    ) -> Result<Option<String>, AdapterError> {
        if prompt.is_empty() {
            return Ok(None);
        }
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let prompt = prompt.to_owned();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [id.as_str()],
            )?;
            let previous: Option<String> = transaction.query_row(
                "SELECT system_prompt FROM session_metadata WHERE session_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )?;
            if previous.as_deref() != Some(prompt.as_str()) {
                transaction.execute(
                    "UPDATE session_metadata SET system_prompt = ?2 WHERE session_id = ?1",
                    params![id, prompt],
                )?;
            }
            transaction.commit()?;
            Ok(Some(previous.unwrap_or_default()))
        })
        .await?
    }

    async fn save_compaction(&mut self, compaction: &Compaction) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let covered = i64::try_from(compaction.covered)?;
        let payload = serde_json::to_string(&compaction.messages)?;
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            connect(&path)?.execute(
                "INSERT INTO compactions(session_id, covered, payload) VALUES (?1, ?2, ?3)",
                params![id, covered, payload],
            )?;
            Ok(())
        })
        .await?
    }

    async fn compaction_guard(&self) -> Result<Option<CompactionGuard>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let payload = connect(&path)?
                .query_row(
                    "SELECT payload FROM compaction_guards WHERE session_id = ?1",
                    [id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            payload
                .map(|payload| Ok(CompactionGuard::from_json(&serde_json::from_str(&payload)?)))
                .transpose()
        })
        .await?
    }

    async fn save_compaction_guard(&mut self, guard: &CompactionGuard) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let payload = guard.to_json().to_string();
        let cooldown_until = (guard.cooldown_until > 0.0).then_some(guard.cooldown_until);
        let cooldown_error = guard.cooldown_error.clone();
        let fallback_streak = i64::from(guard.fallback_streak);
        let ineffective_count = i64::from(guard.ineffective_count);
        let recovery_deadline = (guard.recovery_deadline > 0.0).then_some(guard.recovery_deadline);
        let overload_streak = i64::from(guard.overload_aborts);
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let connection = connect(&path)?;
            connection.execute(
                "INSERT INTO compaction_guards(session_id, payload) VALUES (?1, ?2) \
                 ON CONFLICT(session_id) DO UPDATE SET payload = excluded.payload",
                params![id, payload],
            )?;
            // Mirror the durable guard onto the upstream session metadata columns so Python
            // snapshots and other surfaces observe the same cooldown / streak / breaker state.
            connection.execute(
                "UPDATE session_metadata SET \
                 compression_failure_cooldown_until = ?2, \
                 compression_failure_error = ?3, \
                 compression_fallback_streak = ?4, \
                 compression_ineffective_count = ?5, \
                 compression_recovery_deadline = ?6, \
                 compression_overload_streak = ?7 \
                 WHERE session_id = ?1",
                params![
                    id,
                    cooldown_until,
                    cooldown_error,
                    fallback_streak,
                    ineffective_count,
                    recovery_deadline,
                    overload_streak
                ],
            )?;
            Ok(())
        })
        .await?
    }

    /// Port of `record_auxiliary_usage`: one `session_model_usage` delta under `task`,
    /// leaving the session's own counters and route untouched.
    async fn record_auxiliary_usage(
        &mut self,
        task: &str,
        record: &UsageRecord,
    ) -> Result<(), AdapterError> {
        if task.is_empty() {
            return Ok(());
        }
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let task = task.to_owned();
        let mut record = record.clone();
        // Upstream's auxiliary recorder takes no billing mode.
        record.billing_mode = None;
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [&id],
            )?;
            record_model_usage(&transaction, &id, &task, &record, 1)?;
            transaction.commit()?;
            Ok(())
        })
        .await?
    }

    async fn record_usage(&mut self, record: &UsageRecord) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let record = record.clone();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            apply_usage(&transaction, &id, &record, None)?;
            transaction.commit()?;
            Ok(())
        })
        .await?
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            Ok(connection
                .query_row(
                    "SELECT call_id FROM started_tools WHERE session_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?
    }

    async fn start_tool(&mut self, call_id: &str) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let call_id = call_id.to_owned();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            connect(&path)?.execute(
                "INSERT INTO started_tools(session_id, call_id) VALUES (?1, ?2)",
                params![id, call_id],
            )?;
            Ok(())
        })
        .await?
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        let Message::Tool { tool_call_id, .. } = result else {
            return Err(io::Error::other("tool checkpoint requires a tool result").into());
        };
        self.write_messages(std::slice::from_ref(result), Some(tool_call_id))
            .await
    }
}

fn tool_call_total(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|message| match message {
            Message::AssistantToolCalls { calls, .. } => calls.len(),
            _ => 0,
        })
        .sum()
}

/// Port of upstream's `_bump_session_counters`: every appended message adds one to
/// `message_count` and each assistant tool call adds one to `tool_call_count`, in the
/// same transaction as the insert. A session without a metadata row gets one stamped
/// with `started_at`; a row whose counters are NULL (older import) is recounted from
/// the stored messages instead of being incremented from an unknown base.
pub(crate) fn bump_session_counters(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    appended: i64,
    appended_calls: i64,
) -> Result<(), AdapterError> {
    if appended == 0 {
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    transaction.execute(
        "INSERT INTO session_metadata(session_id, started_at) VALUES (?1, ?2) \
         ON CONFLICT(session_id) DO UPDATE SET started_at = COALESCE(started_at, ?2)",
        params![id, now],
    )?;
    let stored: (Option<i64>, Option<i64>) = transaction.query_row(
        "SELECT message_count, tool_call_count FROM session_metadata WHERE session_id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if let (Some(_), Some(_)) = stored {
        transaction.execute(
            "UPDATE session_metadata SET message_count = message_count + ?2, \
             tool_call_count = tool_call_count + ?3 WHERE session_id = ?1",
            params![id, appended, appended_calls],
        )?;
        return Ok(());
    }
    let mut statement =
        transaction.prepare("SELECT payload FROM messages WHERE session_id = ?1 AND active = 1")?;
    let payloads = statement
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let stored_messages = payloads
        .iter()
        .map(|payload| serde_json::from_str::<Message>(payload))
        .collect::<Result<Vec<_>, _>>()?;
    transaction.execute(
        "UPDATE session_metadata SET message_count = ?2, tool_call_count = ?3 \
         WHERE session_id = ?1",
        params![
            id,
            count(stored_messages.len() as u64),
            count(tool_call_total(&stored_messages) as u64)
        ],
    )?;
    Ok(())
}

fn count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Port of upstream's `update_token_counts` for the main loop. With `absolute` unset
/// (the per-call path every pinned caller uses, CLI and gateway alike) counters and cost
/// add to the stored totals; with `Some(api_calls)` (the cumulative path) the counters,
/// cost and call count are set directly. The route columns fill only while empty, and
/// the first accounted call of a session (no recorded API calls) replaces the requested
/// route. Incremental updates also add to the `session_model_usage` row of the route
/// active for that call, so a mid-session model switch is split correctly; absolute
/// updates cannot be split back into routes and skip it.
fn apply_usage(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    record: &UsageRecord,
    absolute: Option<i64>,
) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT INTO session_metadata(session_id) VALUES (?1) ON CONFLICT(session_id) DO NOTHING",
        [id],
    )?;
    let (existing_model, existing_provider, calls): (Option<String>, Option<String>, Option<i64>) =
        transaction.query_row(
            "SELECT model, billing_provider, api_call_count FROM session_metadata \
             WHERE session_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    if calls.unwrap_or(0) == 0
        && record.model.is_some()
        && record.billing_provider.is_some()
        && (existing_model != record.model || existing_provider != record.billing_provider)
    {
        transaction.execute(
            "UPDATE session_metadata SET model = ?2, billing_provider = ?3, \
             billing_base_url = ?4, billing_mode = ?5 WHERE session_id = ?1",
            params![
                id,
                record.model,
                record.billing_provider,
                record.billing_base_url,
                record.billing_mode
            ],
        )?;
    }
    let usage = &record.usage;
    let columns = [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_write_tokens",
        "reasoning_tokens",
    ];
    let mut assignments: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let slot = index + 2;
            if absolute.is_some() {
                format!("{column} = ?{slot}")
            } else {
                format!("{column} = COALESCE({column}, 0) + ?{slot}")
            }
        })
        .collect();
    assignments.push(if absolute.is_some() {
        "estimated_cost_usd = COALESCE(?7, 0)".to_owned()
    } else {
        "estimated_cost_usd = COALESCE(estimated_cost_usd, 0) + COALESCE(?7, 0)".to_owned()
    });
    assignments.push(if absolute.is_some() {
        "api_call_count = ?15".to_owned()
    } else {
        "api_call_count = COALESCE(api_call_count, 0) + ?15".to_owned()
    });
    assignments.push(if absolute.is_some() {
        "actual_cost_usd = CASE WHEN ?16 IS NULL THEN actual_cost_usd ELSE ?16 END".to_owned()
    } else {
        "actual_cost_usd = CASE WHEN ?16 IS NULL THEN actual_cost_usd \
            ELSE COALESCE(actual_cost_usd, 0) + ?16 END"
            .to_owned()
    });
    let sql = format!(
        "UPDATE session_metadata SET {}, \
            cost_status = COALESCE(?8, cost_status), \
            cost_source = COALESCE(?9, cost_source), \
            pricing_version = COALESCE(?10, pricing_version), \
            billing_provider = COALESCE(billing_provider, ?11), \
            billing_base_url = COALESCE(billing_base_url, ?12), \
            billing_mode = COALESCE(billing_mode, ?13), \
            model = COALESCE(model, ?14) \
         WHERE session_id = ?1",
        assignments.join(", "),
    );
    let api_calls = absolute.unwrap_or(1);
    transaction.execute(
        &sql,
        params![
            id,
            count(usage.input_tokens),
            count(usage.output_tokens),
            count(usage.cache_read_tokens),
            count(usage.cache_write_tokens),
            count(usage.reasoning_tokens),
            record.estimated_cost_usd,
            record.cost_status,
            record.cost_source,
            record.pricing_version,
            record.billing_provider,
            record.billing_base_url,
            record.billing_mode,
            record.model,
            api_calls,
            record.actual_cost_usd,
        ],
    )?;
    if absolute.is_none() {
        record_model_usage(transaction, id, "", record, api_calls)?;
    }
    Ok(())
}

/// Port of `_record_model_usage`: add one usage delta to the `session_model_usage` row of
/// `(model, provider, base URL, billing mode, task)`. A main-loop row (`task` empty) falls
/// back to the session's route for what the record omits, after the session update; an
/// auxiliary row never inherits the main-loop route, so missing fields stay
/// `unknown`/empty.
fn record_model_usage(
    transaction: &rusqlite::Transaction<'_>,
    id: &str,
    task: &str,
    record: &UsageRecord,
    api_calls: i64,
) -> rusqlite::Result<()> {
    type Route = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let session: Route = if task.is_empty() {
        transaction
            .query_row(
                "SELECT model, billing_provider, billing_base_url, billing_mode \
                 FROM session_metadata WHERE session_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .unwrap_or_default()
    } else {
        (None, None, None, None)
    };
    let pick = |own: &Option<String>, fallback: Option<String>| {
        own.clone()
            .filter(|value| !value.is_empty())
            .or(fallback.filter(|value| !value.is_empty()))
    };
    let model = pick(&record.model, session.0).unwrap_or_else(|| "unknown".to_owned());
    let provider = pick(&record.billing_provider, session.1).unwrap_or_default();
    let base_url = pick(&record.billing_base_url, session.2).unwrap_or_default();
    let mode = pick(&record.billing_mode, session.3).unwrap_or_default();
    let usage = &record.usage;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    transaction.execute(
        "INSERT INTO session_model_usage (\
            session_id, model, billing_provider, billing_base_url, billing_mode, task, \
            api_call_count, input_tokens, output_tokens, cache_read_tokens, \
            cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
            cost_status, cost_source, first_seen, last_seen) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?17) \
         ON CONFLICT(session_id, model, billing_provider, billing_base_url, billing_mode, task) \
         DO UPDATE SET \
            api_call_count = api_call_count + excluded.api_call_count, \
            input_tokens = input_tokens + excluded.input_tokens, \
            output_tokens = output_tokens + excluded.output_tokens, \
            cache_read_tokens = cache_read_tokens + excluded.cache_read_tokens, \
            cache_write_tokens = cache_write_tokens + excluded.cache_write_tokens, \
            reasoning_tokens = reasoning_tokens + excluded.reasoning_tokens, \
            estimated_cost_usd = estimated_cost_usd + excluded.estimated_cost_usd, \
            actual_cost_usd = actual_cost_usd + excluded.actual_cost_usd, \
            cost_status = COALESCE(excluded.cost_status, cost_status), \
            cost_source = COALESCE(excluded.cost_source, cost_source), \
            last_seen = excluded.last_seen",
        params![
            id,
            model,
            provider,
            base_url,
            mode,
            task,
            api_calls,
            count(usage.input_tokens),
            count(usage.output_tokens),
            count(usage.cache_read_tokens),
            count(usage.cache_write_tokens),
            count(usage.reasoning_tokens),
            record.estimated_cost_usd.unwrap_or(0.0),
            record.actual_cost_usd.unwrap_or(0.0),
            record.cost_status,
            record.cost_source,
            now,
        ],
    )?;
    Ok(())
}

/// One `session_model_usage` row: the usage of one route (and task) inside a session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelUsageRow {
    pub model: String,
    pub billing_provider: String,
    pub billing_base_url: String,
    pub billing_mode: String,
    /// Empty for the main loop; auxiliary calls name their task (`compression`).
    pub task: String,
    pub api_call_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub estimated_cost_usd: f64,
    pub actual_cost_usd: f64,
    pub cost_status: Option<String>,
    pub cost_source: Option<String>,
}

/// Durable per-session usage counters as stored in `session_metadata`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionUsageTotals {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub estimated_cost_usd: f64,
    pub actual_cost_usd: f64,
    pub cost_status: Option<String>,
    pub cost_source: Option<String>,
    pub pricing_version: Option<String>,
    pub billing_provider: Option<String>,
    pub billing_mode: Option<String>,
    pub model: Option<String>,
    pub api_call_count: i64,
}

impl SqliteSession {
    /// Whether this session carries the durable pin flag.
    pub async fn pinned(&self) -> Result<bool, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let pinned: Option<i64> = connection
                .query_row(
                    "SELECT pinned FROM session_metadata WHERE session_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(pinned.unwrap_or(0) != 0)
        })
        .await?
    }

    /// Set the durable archive flag on this session's metadata.
    pub async fn set_archived(&self, archived: bool) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let connection = connect(&path)?;
            connection.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [&id],
            )?;
            connection.execute(
                "UPDATE session_metadata SET archived = ?2 WHERE session_id = ?1",
                params![id, if archived { 1 } else { 0 }],
            )?;
            Ok(())
        })
        .await?
    }

    /// Set the durable hidden flag on this session's metadata.
    pub async fn set_hidden(&self, hidden: bool) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let connection = connect(&path)?;
            connection.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [&id],
            )?;
            connection.execute(
                "UPDATE session_metadata SET hidden = ?2 WHERE session_id = ?1",
                params![id, if hidden { 1 } else { 0 }],
            )?;
            Ok(())
        })
        .await?
    }

    /// Set the durable "keep" flag on this session's metadata.
    pub async fn set_pinned(&self, pinned: bool) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let connection = connect(&path)?;
            connection.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [&id],
            )?;
            connection.execute(
                "UPDATE session_metadata SET pinned = ?2 WHERE session_id = ?1",
                params![id, if pinned { 1 } else { 0 }],
            )?;
            Ok(())
        })
        .await?
    }

    /// Remove every row this session owns (`/quit --delete`: `SessionDB.delete_session`).
    pub async fn delete(self) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            delete_session_rows(&transaction, &id)?;
            transaction.commit()?;
            Ok(())
        })
        .await?
    }
}

impl SqliteSession {
    /// Return this session's display title, if one has been assigned.
    pub async fn title(&self) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            Ok(connection
                .query_row(
                    "SELECT title FROM session_metadata WHERE session_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten())
        })
        .await?
    }

    /// Set the title. Returns the ID of another session that already owns the title.
    pub async fn set_title(&self, title: String) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut connection = connect(&path)?;
            let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            initialize_session_schema(&transaction)?;
            let existing: Option<String> = transaction
                .query_row(
                    "SELECT session_id FROM session_metadata WHERE title = ?1 AND session_id != ?2 LIMIT 1",
                    rusqlite::params![title, id],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.is_some() {
                transaction.commit()?;
                return Ok(existing);
            }
            transaction.execute(
                "INSERT INTO session_metadata(session_id, title) VALUES (?1, ?2) \
                 ON CONFLICT(session_id) DO UPDATE SET title = excluded.title",
                rusqlite::params![id, title],
            )?;
            transaction.commit()?;
            Ok(None)
        })
        .await?
    }

    /// The per-route breakdown of this session's usage, ordered by task, model and route.
    pub async fn model_usage(&self) -> Result<Vec<ModelUsageRow>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let mut statement = connection.prepare(
                "SELECT model, billing_provider, billing_base_url, billing_mode, task, \
                 api_call_count, input_tokens, output_tokens, cache_read_tokens, \
                 cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
                 cost_status, cost_source FROM session_model_usage WHERE session_id = ?1 \
                 ORDER BY task, model, billing_provider, billing_base_url, billing_mode",
            )?;
            let rows = statement.query_map([id], |row| {
                Ok(ModelUsageRow {
                    model: row.get(0)?,
                    billing_provider: row.get(1)?,
                    billing_base_url: row.get(2)?,
                    billing_mode: row.get(3)?,
                    task: row.get(4)?,
                    api_call_count: row.get(5)?,
                    input_tokens: row.get(6)?,
                    output_tokens: row.get(7)?,
                    cache_read_tokens: row.get(8)?,
                    cache_write_tokens: row.get(9)?,
                    reasoning_tokens: row.get(10)?,
                    estimated_cost_usd: row.get(11)?,
                    actual_cost_usd: row.get(12)?,
                    cost_status: row.get(13)?,
                    cost_source: row.get(14)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?
    }

    /// Upstream's `update_token_counts(absolute=True)`: set the session counters, cost and
    /// call count to cumulative totals (the record carries the totals, not a delta). It
    /// writes no `session_model_usage` row because cumulative totals cannot be split back
    /// into routes.
    pub async fn set_usage_absolute(
        &mut self,
        record: &UsageRecord,
        api_call_count: u64,
    ) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let record = record.clone();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            apply_usage(&transaction, &id, &record, Some(count(api_call_count)))?;
            transaction.commit()?;
            Ok(())
        })
        .await?
    }

    /// The last prompt-cache clock event stored on this session (`sessions.prompt_cache_clock`).
    pub async fn prompt_cache_clock(&self) -> Result<Option<String>, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let stored: Option<Option<String>> = connection
                .query_row(
                    "SELECT prompt_cache_clock FROM session_metadata WHERE session_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(stored.flatten())
        })
        .await?
    }

    /// Replace the session's stored prompt-cache clock event (`None` clears it).
    pub async fn set_prompt_cache_clock(&self, raw: Option<&str>) -> Result<(), AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let raw = raw.map(str::to_owned);
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let connection = connect(&path)?;
            connection.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [id.as_str()],
            )?;
            connection.execute(
                "UPDATE session_metadata SET prompt_cache_clock = ?2 WHERE session_id = ?1",
                params![id, raw],
            )?;
            Ok(())
        })
        .await?
    }

    /// Durable context generation: compactions committed for this session bound the saved clock.
    pub async fn prompt_cache_generation(&self) -> Result<u64, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM compactions WHERE session_id = ?1",
                [id],
                |row| row.get(0),
            )?;
            Ok(count.max(0) as u64)
        })
        .await?
    }

    /// The accumulated usage counters of this session; zero when nothing was recorded.
    pub async fn usage_totals(&self) -> Result<SessionUsageTotals, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        tokio::task::spawn_blocking(move || {
            let connection = connect(&path)?;
            let totals = connection
                .query_row(
                    "SELECT COALESCE(input_tokens, 0), COALESCE(output_tokens, 0), \
                     COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0), \
                     COALESCE(reasoning_tokens, 0), COALESCE(estimated_cost_usd, 0), \
                     COALESCE(actual_cost_usd, 0), \
                     cost_status, cost_source, pricing_version, billing_provider, \
                     billing_mode, model, COALESCE(api_call_count, 0) \
                     FROM session_metadata WHERE session_id = ?1",
                    [id],
                    |row| {
                        Ok(SessionUsageTotals {
                            input_tokens: row.get(0)?,
                            output_tokens: row.get(1)?,
                            cache_read_tokens: row.get(2)?,
                            cache_write_tokens: row.get(3)?,
                            reasoning_tokens: row.get(4)?,
                            estimated_cost_usd: row.get(5)?,
                            actual_cost_usd: row.get(6)?,
                            cost_status: row.get(7)?,
                            cost_source: row.get(8)?,
                            pricing_version: row.get(9)?,
                            billing_provider: row.get(10)?,
                            billing_mode: row.get(11)?,
                            model: row.get(12)?,
                            api_call_count: row.get(13)?,
                        })
                    },
                )
                .optional()?;
            Ok(totals.unwrap_or_default())
        })
        .await?
    }

    async fn write_messages(
        &self,
        messages: &[Message],
        finished_call: Option<&str>,
    ) -> Result<(), AdapterError> {
        let payloads = messages
            .iter()
            .map(serde_json::to_string)
            .collect::<Result<Vec<_>, _>>()?;
        let appended = count(messages.len() as u64);
        let appended_calls = count(tool_call_total(messages) as u64);
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        let finished_call = finished_call.map(str::to_owned);
        // Keep a reference to the lease until this worker exits, even if its awaiter is dropped.
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction = connection.transaction()?;
            if let Some(call_id) = finished_call {
                let deleted = transaction.execute(
                    "DELETE FROM started_tools WHERE session_id = ?1 AND call_id = ?2",
                    params![id, call_id],
                )?;
                if deleted != 1 {
                    return Err(io::Error::other("tool result has no matching checkpoint").into());
                }
            }
            {
                let mut insert = transaction.prepare(
                    "INSERT INTO messages(session_id, payload, timestamp) VALUES (?1, ?2, ?3)",
                )?;
                for payload in payloads {
                    insert.execute(params![id, payload, timestamp])?;
                }
            }
            bump_session_counters(&transaction, &id, appended, appended_calls)?;
            transaction.commit()?;
            Ok(())
        })
        .await?
    }
}

/// Offline recovery report: canonical table row counts copied into a fresh output database.
#[derive(Clone, Debug, PartialEq)]
pub struct RecoveryRebuild {
    pub source: String,
    pub output: String,
    pub tables: Vec<(String, u64)>,
}

/// Initialize the canonical schema at `db_path` without creating a session.
pub fn initialize_session_store(db_path: &Path) -> Result<(), AdapterError> {
    let mut connection = connect(db_path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    initialize_session_schema(&transaction)?;
    transaction.commit()?;
    Ok(())
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Rebuild canonical session data into a fresh output database from a disposable copy of the
/// source. The source and its sidecars are never opened directly.
/// Size and modification time of a store and its sidecars, used to detect a source that changed
/// while recovery copied it.
fn source_bundle_fingerprint(
    source: &Path,
) -> Result<Vec<(String, u64, Option<std::time::SystemTime>)>, AdapterError> {
    let mut parts = Vec::new();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = if suffix.is_empty() {
            source.to_path_buf()
        } else {
            sqlite_sidecar(source, suffix)
        };
        match fs::metadata(&path) {
            Ok(metadata) => parts.push((
                path.display().to_string(),
                metadata.len(),
                metadata.modified().ok(),
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                parts.push((path.display().to_string(), 0, None));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(parts)
}

pub fn recover_session_database(
    source: &Path,
    output: &Path,
) -> Result<RecoveryRebuild, AdapterError> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other("source is not a regular file").into()),
        Err(error) => return Err(error.into()),
    }
    if output.exists() {
        return Err(io::Error::other("output database already exists").into());
    }
    let parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("output database has no parent directory"))?;
    // Copy the bundle aside and verify the source did not change during the copy, as upstream's
    // offline recovery does. The staged output is renamed into place only after the copy succeeds.
    let before = source_bundle_fingerprint(source)?;
    let temporary = tempfile::TempDir::new_in(parent)?;
    let temporary_path = temporary.path().canonicalize()?;
    let copied = temporary_path.join("source.db");
    fs::copy(source, &copied)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar(source, suffix);
        if sidecar.is_file() {
            fs::copy(&sidecar, sqlite_sidecar(&copied, suffix))?;
        }
    }
    if source_bundle_fingerprint(source)? != before {
        return Err(io::Error::other(
            "the source database bundle changed while it was being copied; stop every process using this profile and retry",
        )
        .into());
    }
    let staged = temporary_path.join("recovered.db");
    initialize_session_store(&staged)?;
    let mut connection = connect(&staged)?;
    // The staged schema init stamps our one-time migration marker; the recovered store must
    // reflect the source's own state so a legacy source still runs the seed on first open and
    // source `state_meta` rows copy without a primary-key conflict.
    connection.execute(
        "DELETE FROM state_meta WHERE key = ?1",
        [SESSION_MODEL_USAGE_SEED_KEY],
    )?;
    connection.execute(
        "ATTACH DATABASE ?1 AS src",
        [copied.to_string_lossy().as_ref()],
    )?;
    // Every ordinary table in the source, not a fixed list, so tables added by later features
    // (compaction_guards, ...) are never silently dropped. Virtual tables and their shadow
    // tables are rebuilt by SQLite itself, and sqlite_* tables are internal.
    let tables: Vec<String> = {
        // `pragma_table_list` types each table exactly: 'table', 'virtual' or 'shadow' (the
        // backing tables of a virtual table), so no name-prefix guessing is needed.
        let mut statement = connection.prepare(
            "SELECT name FROM pragma_table_list WHERE schema = 'src' AND type = 'table' \
             AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut copied_tables = Vec::new();
    for table in tables.iter().map(String::as_str) {
        let source_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM src.sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !source_exists {
            continue;
        }
        let destination_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )?;
        if !destination_exists {
            // Auxiliary tables (approvals, cron fences, delivery ledger, run reservations) are
            // created lazily by their own constructors. Recreate the source's DDL so the copy
            // does not silently drop them.
            let ddl: Option<String> = transaction
                .query_row(
                    "SELECT sql FROM src.sqlite_master WHERE type='table' AND name=?1",
                    [table],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(ddl) = ddl.filter(|sql| !sql.trim().is_empty()) else {
                continue;
            };
            transaction.execute_batch(&ddl)?;
            let indexes = transaction
                .prepare(
                    "SELECT sql FROM src.sqlite_master WHERE type='index' AND tbl_name=?1 AND sql IS NOT NULL",
                )?
                .query_map([table], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for index in indexes {
                transaction.execute_batch(&index)?;
            }
            let triggers = transaction
                .prepare(
                    "SELECT sql FROM src.sqlite_master WHERE type='trigger' AND tbl_name=?1 AND sql IS NOT NULL",
                )?
                .query_map([table], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for trigger in triggers {
                transaction.execute_batch(&trigger)?;
            }
        }
        let source_columns = transaction
            .prepare(&format!(
                "PRAGMA src.table_info({})",
                quote_identifier(table)
            ))?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        let destination_columns = transaction
            .prepare(&format!(
                "PRAGMA main.table_info({})",
                quote_identifier(table)
            ))?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        let columns = destination_columns
            .iter()
            .filter(|column| source_columns.contains(*column))
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>();
        if columns.is_empty() {
            continue;
        }
        let column_list = columns.join(", ");
        transaction.execute(
            &format!(
                "INSERT INTO main.{} ({column_list}) SELECT {column_list} FROM src.{}",
                quote_identifier(table),
                quote_identifier(table)
            ),
            [],
        )?;
        let count: i64 = transaction.query_row(
            &format!("SELECT COUNT(*) FROM main.{}", quote_identifier(table)),
            [],
            |row| row.get(0),
        )?;
        copied_tables.push((table.to_owned(), count.max(0) as u64));
    }
    transaction.commit()?;
    connection.execute("DETACH DATABASE src", [])?;
    drop(connection);
    // Publish without clobbering: hard_link fails if the output appeared since the early check.
    fs::hard_link(&staged, output).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            error
        } else {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot publish the recovered database without overwriting ({error}); \
                     the filesystem may not support hard links"
                ),
            )
        }
    })?;
    let _ = fs::remove_file(&staged);
    Ok(RecoveryRebuild {
        source: source.display().to_string(),
        output: output.display().to_string(),
        tables: copied_tables,
    })
}

/// A rewind the store declines; nothing changes.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RewindRefused {
    /// The session holds no user message.
    #[error("no user message found to rewind")]
    NoUserMessage,
    /// Every remaining user turn lies inside the compacted prefix, so the summary that replaced
    /// it would no longer match the stored rows.
    #[error("target user message is no longer in session history")]
    BeforeCompaction,
}

/// What a durable rewind removed.
#[derive(Clone, Debug, PartialEq)]
pub struct Rewound {
    /// The soft-deleted messages, oldest first; the first is the user turn that was backed up.
    pub removed: Vec<Message>,
    /// User turns actually undone (`turns` clamped to the oldest rewindable turn).
    pub turns_undone: usize,
}

impl SqliteSession {
    /// Port of `SessionDB.rewind_user_turn` for `/undo N` and `/retry` (N = 1): soft-delete
    /// (`active = 0`) the Nth-from-last user message and every row after it, clamping to the
    /// oldest rewindable turn. A user turn inside the compacted prefix is not rewindable:
    /// the compaction keeps its `covered` count valid because only rows at or after it go.
    /// In the same transaction a checkpoint for a tool call that was removed is dropped, the
    /// live message and tool-call counters are recounted from the remaining rows, and
    /// `rewind_count` increments. Usage totals are real spend and stay untouched.
    pub async fn rewind_user_turns(&mut self, turns: usize) -> Result<Rewound, AdapterError> {
        let path = self.db_path.clone();
        let id = self.id.to_string();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            let mut connection = connect(&path)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rows = {
                let mut statement = transaction.prepare(
                    "SELECT sequence, payload FROM messages \
                     WHERE session_id = ?1 AND active = 1 ORDER BY sequence",
                )?;
                let rows = statement
                    .query_map([&id], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter()
                    .map(|(sequence, payload)| {
                        Ok((sequence, serde_json::from_str::<Message>(&payload)?))
                    })
                    .collect::<Result<Vec<_>, AdapterError>>()?
            };
            let covered: i64 = transaction
                .query_row(
                    "SELECT covered FROM compactions WHERE session_id = ?1 \
                     ORDER BY sequence DESC LIMIT 1",
                    [&id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let covered = usize::try_from(covered)?;
            let users: Vec<usize> = rows
                .iter()
                .enumerate()
                .filter(|(_, (_, message))| matches!(message, Message::User { .. }))
                .map(|(index, _)| index)
                .collect();
            if users.is_empty() {
                return Err(RewindRefused::NoUserMessage.into());
            }
            let eligible: Vec<usize> = users
                .into_iter()
                .filter(|index| *index >= covered)
                .collect();
            if eligible.is_empty() {
                return Err(RewindRefused::BeforeCompaction.into());
            }
            let turns_undone = turns.max(1).min(eligible.len());
            let target = eligible[eligible.len() - turns_undone];
            let first_sequence = rows[target].0;
            let removed: Vec<Message> = rows[target..]
                .iter()
                .map(|(_, message)| message.clone())
                .collect();
            transaction.execute(
                "UPDATE messages SET active = 0 \
                 WHERE session_id = ?1 AND sequence >= ?2 AND active = 1",
                params![id, first_sequence],
            )?;
            let started: Option<String> = transaction
                .query_row(
                    "SELECT call_id FROM started_tools WHERE session_id = ?1",
                    [&id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(call_id) = started
                && removed.iter().any(|message| match message {
                    Message::AssistantToolCalls { calls, .. } => {
                        calls.iter().any(|call| call.id == call_id)
                    }
                    _ => false,
                })
            {
                transaction.execute("DELETE FROM started_tools WHERE session_id = ?1", [&id])?;
            }
            let kept = &rows[..target];
            let kept_calls: usize = kept
                .iter()
                .map(|(_, message)| tool_call_total(std::slice::from_ref(message)))
                .sum();
            transaction.execute(
                "INSERT INTO session_metadata(session_id) VALUES (?1) \
                 ON CONFLICT(session_id) DO NOTHING",
                [&id],
            )?;
            transaction.execute(
                "UPDATE session_metadata SET message_count = ?2, tool_call_count = ?3, \
                 rewind_count = COALESCE(rewind_count, 0) + 1 WHERE session_id = ?1",
                params![id, count(kept.len() as u64), count(kept_calls as u64)],
            )?;
            transaction.commit()?;
            Ok(Rewound {
                removed,
                turns_undone,
            })
        })
        .await?
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;
    use rusqlite::params;

    fn create(root: &Path, archived_columns: bool) {
        let path = root.join("sessions.sqlite3");
        let connection = Connection::open(&path).unwrap();
        let archived = if archived_columns {
            " , archived INTEGER NOT NULL DEFAULT 0, auto_archived INTEGER NOT NULL DEFAULT 0"
        } else {
            ""
        };
        connection
            .execute_batch(&format!(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                    content TEXT, sequence INTEGER NOT NULL
                 );
                 CREATE TABLE session_metadata (
                    session_id TEXT PRIMARY KEY, source TEXT{archived}
                 );"
            ))
            .unwrap();
        for (id, source, archived, auto_archived) in [
            ("a", "cli", 0, 0),
            ("b", "telegram", 0, 0),
            ("c", "cli", 0, 0),
            ("archived", "cli", 1, 0),
            ("auto", "telegram", 0, 1),
        ] {
            let sql = if archived_columns {
                "INSERT INTO session_metadata(session_id, source, archived, auto_archived) VALUES(?1, ?2, ?3, ?4)"
            } else {
                "INSERT INTO session_metadata(session_id, source) VALUES(?1, ?2)"
            };
            if archived_columns {
                connection
                    .execute(sql, params![id, source, archived, auto_archived])
                    .unwrap();
            } else {
                connection.execute(sql, params![id, source]).unwrap();
            }
            connection
                .execute(
                    "INSERT INTO messages(session_id, role, content, sequence) VALUES(?1, 'user', 'x', 1)",
                    [id],
                )
                .unwrap();
        }
    }

    #[test]
    fn counts_sessions_messages_and_sources() {
        let temporary = tempfile::tempdir().unwrap();
        create(temporary.path(), false);
        let stats = session_stats(temporary.path()).unwrap();
        assert_eq!(stats.sessions, 5);
        assert_eq!(stats.messages, 5);
        assert_eq!(
            stats.sources,
            vec![("cli".to_owned(), 3), ("telegram".to_owned(), 2)]
        );
        assert!(stats.database_bytes > 0);
    }

    #[test]
    fn archived_sessions_are_excluded_when_columns_exist() {
        let temporary = tempfile::tempdir().unwrap();
        create(temporary.path(), true);
        let stats = session_stats(temporary.path()).unwrap();
        assert_eq!(stats.sessions, 3);
        assert_eq!(stats.messages, 5);
        assert_eq!(
            stats.sources,
            vec![("cli".to_owned(), 2), ("telegram".to_owned(), 1)]
        );
    }

    #[test]
    fn a_missing_database_is_empty() {
        let temporary = tempfile::tempdir().unwrap();
        let stats = session_stats(temporary.path()).unwrap();
        assert_eq!(stats.sessions, 0);
        assert_eq!(stats.messages, 0);
        assert!(stats.sources.is_empty());
        assert_eq!(stats.database_bytes, 0);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use tempfile::TempDir;

    fn store(path: &Path) {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (
                    id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                    content TEXT, sequence INTEGER NOT NULL
                 );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, role, content, sequence) VALUES('s','user','hi',1)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn a_failed_snapshot_keeps_the_existing_destination() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("broken.db");
        fs::write(&source, b"not a database").unwrap();
        let destination = temporary.path().join("snapshot.db");
        fs::write(&destination, b"previous").unwrap();
        assert!(snapshot_database(&source, &destination).is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"previous");
    }

    #[test]
    fn a_snapshot_refuses_to_replace_its_source() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("source.db");
        store(&source);
        assert!(snapshot_database(&source, &source).is_err());
        assert!(source.is_file());
    }

    #[test]
    fn a_successful_snapshot_replaces_the_destination() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("source.db");
        store(&source);
        let destination = temporary.path().join("snapshot.db");
        fs::write(&destination, b"previous").unwrap();
        snapshot_database(&source, &destination).unwrap();
        let snapshot = Connection::open(destination.canonicalize().unwrap()).unwrap();
        let rows: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn recovery_copies_auxiliary_tables_in_one_pass_and_the_output_is_private() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let source = root.join("source.db");
        initialize_session_store(&source).unwrap();
        {
            let connection = Connection::open(&source).unwrap();
            connection
                .execute_batch(
                    "INSERT INTO session_metadata(session_id) VALUES ('s1');
                     CREATE TABLE permanent_approvals (pattern TEXT PRIMARY KEY, granted_at REAL);
                     INSERT INTO permanent_approvals VALUES ('rm *', 1.0);
                     CREATE TABLE cron_outcomes (job_id TEXT, occurrence TEXT, outcome TEXT);
                     INSERT INTO cron_outcomes VALUES ('j', 'o', 'succeeded');
                     CREATE TABLE delivery_ledger (id TEXT PRIMARY KEY, state TEXT);
                     INSERT INTO delivery_ledger VALUES ('d', 'pending');
                     CREATE TABLE run_idempotency (key TEXT PRIMARY KEY, run_id TEXT);
                     INSERT INTO run_idempotency VALUES ('k', 'r');
                     INSERT INTO compaction_guards VALUES ('s1', '{}');
                     CREATE TABLE future_feature (k TEXT PRIMARY KEY, v TEXT);
                     CREATE INDEX future_feature_v ON future_feature(v);
                     INSERT INTO future_feature VALUES ('a', 'b');
                     CREATE TRIGGER future_feature_t AFTER INSERT ON future_feature BEGIN SELECT 1; END;",
                )
                .unwrap();
        }
        let output = root.join("recovered.db");
        let report = recover_session_database(&source, &output).unwrap();
        for table in [
            "permanent_approvals",
            "cron_outcomes",
            "delivery_ledger",
            "run_idempotency",
            "compaction_guards",
            "future_feature",
        ] {
            assert!(
                report
                    .tables
                    .iter()
                    .any(|(name, rows)| name == table && *rows == 1),
                "{table} not copied: {:?}",
                report.tables
            );
        }
        assert!(source.is_file(), "recovery must not touch its source");
        let triggers: i64 = Connection::open(&output)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name='future_feature_t'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 1);
        // Publishing never clobbers an output that appeared meanwhile.
        assert!(recover_session_database(&source, &output).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&output).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_store_and_lock_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap().join("state");
        let (root, locks) = prepare_profile_layout(&root).unwrap();
        let database = root.join("sessions.sqlite3");
        drop(connect(&database).unwrap());
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&database), 0o600);
        assert_eq!(mode(&locks), 0o700);
        // A loose existing store is tightened on the next open.
        fs::set_permissions(&database, fs::Permissions::from_mode(0o644)).unwrap();
        drop(connect(&database).unwrap());
        assert_eq!(mode(&database), 0o600);
    }

    #[test]
    fn journal_mode_checks_only_the_header() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        let junk = root.join("junk.db");
        fs::write(&junk, b"short").unwrap();
        assert!(set_journal_mode(&junk, "wal", false).is_err());
        let source = root.join("ok.db");
        store(&source);
        assert_eq!(set_journal_mode(&source, "wal", false).unwrap(), "wal");
        assert_eq!(set_journal_mode(&source, "delete", true).unwrap(), "delete");
    }

    #[test]
    fn a_failed_recovery_leaves_no_output_database() {
        let temporary = TempDir::new().unwrap();
        let source = temporary.path().join("broken.db");
        fs::write(&source, b"not a database").unwrap();
        let output = temporary.path().join("recovered.db");
        assert!(recover_session_database(&source, &output).is_err());
        assert!(!output.exists());
    }
}
