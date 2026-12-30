#![forbid(unsafe_code)]

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_runtime::compaction::CompactionGuard;
use hermes_sqlite::SqliteSession;

#[tokio::test]
async fn compaction_guard_survives_a_reopen_and_is_per_session() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "hello".into(),
        }])
        .await
        .unwrap();
    assert_eq!(session.compaction_guard().await.unwrap(), None);

    let guard = CompactionGuard {
        ineffective_count: 2,
        fallback_streak: 1,
        cooldown_until: 1_900_000_000.5,
        cooldown_error: Some("model refused".into()),
        recovery_deadline: 1_900_000_300.0,
        timeout_failures: 2,
        truncation_failures: 0,
        overload_aborts: 1,
        verify_pending: true,
        structural_backoff_until: 1_900_000_100.5,
        structural_len: 7,
        fallback_probe_at: 1_900_000_200.0,
        micro_turns_since_pass: 2,
        micro_consecutive_failures: 1,
        micro_last_failure_cursor: 4,
    };
    session.save_compaction_guard(&guard).await.unwrap();
    let mut updated = guard.clone();
    updated.ineffective_count = 1;
    session.save_compaction_guard(&updated).await.unwrap();
    drop(session);

    let reopened = SqliteSession::open(root.clone(), id.clone(), true)
        .await
        .unwrap();
    assert_eq!(
        reopened.compaction_guard().await.unwrap(),
        Some(updated.clone())
    );
    // The durable guard is mirrored onto the upstream session metadata columns.
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    type GuardColumns = (
        Option<f64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<f64>,
        Option<i64>,
    );
    let (cooldown, error, streak, ineffective, recovery, overload): GuardColumns = connection
        .query_row(
            "SELECT compression_failure_cooldown_until, compression_failure_error, \
                    compression_fallback_streak, compression_ineffective_count, \
                    compression_recovery_deadline, compression_overload_streak \
             FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(cooldown, Some(updated.cooldown_until));
    assert_eq!(error.as_deref(), Some("model refused"));
    assert_eq!(streak, Some(1));
    assert_eq!(ineffective, Some(1));
    assert_eq!(recovery, Some(updated.recovery_deadline));
    assert_eq!(overload, Some(1));

    let other = SqliteSession::open(root, SessionId::new_interactive(), false)
        .await
        .unwrap();
    assert_eq!(other.compaction_guard().await.unwrap(), None);
}
