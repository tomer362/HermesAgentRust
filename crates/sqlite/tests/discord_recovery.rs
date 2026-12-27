use hermes_sqlite::{
    DISCORD_RECOVERY_DB, RecoveryMessage, SqliteDiscordRecovery, discord_recovery_path,
};
use rusqlite::Connection;

fn message(id: &str) -> RecoveryMessage {
    RecoveryMessage {
        message_id: id.to_owned(),
        channel_id: "chan-1".to_owned(),
        thread_id: Some("thread-1".to_owned()),
        parent_channel_id: Some("chan-1".to_owned()),
        author_id: "author-1".to_owned(),
        created_at: Some("2026-01-01T00:00:00Z".to_owned()),
    }
}

#[test]
fn ledger_records_lifecycle_completion_attempts_cursors_and_scans() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteDiscordRecovery::open(dir.path());
    assert_eq!(
        discord_recovery_path(dir.path()),
        dir.path().join("gateway").join(DISCORD_RECOVERY_DB)
    );

    // A scan's discovered write preserves an in-flight claim and a completed row.
    store.record_seen(&message("m1"), "discovered").unwrap();
    store.record_attempt("m1", "queued", None).unwrap();
    store.record_seen(&message("m1"), "discovered").unwrap();
    assert!(store.active_claim("m1").unwrap());
    assert!(store.attempts_exhausted("m1", 1).unwrap());
    assert!(!store.attempts_exhausted("m1", 2).unwrap());

    store.record_processing_start("m1", true).unwrap();
    assert!(store.active_claim("m1").unwrap());
    store.record_processing_complete("m1", "failed").unwrap();
    assert!(!store.is_complete("m1").unwrap());
    assert!(!store.active_claim("m1").unwrap());

    // A successful unanchored final completes the row even when status was failed previously.
    store.record_processing_complete("m1", "success").unwrap();
    assert!(store.is_complete("m1").unwrap());

    // Unanchored failure leaves the row incomplete; anchored response completes it.
    store.record_seen(&message("m2"), "processing").unwrap();
    store.record_response("m2", false, None).unwrap();
    assert!(!store.is_complete("m2").unwrap());
    store.record_response("m2", true, Some("resp-2")).unwrap();
    assert!(store.is_complete("m2").unwrap());
    // The completed response advances the thread-scoped cursor to the inbound id.
    assert_eq!(store.cursor("thread-1").unwrap().as_deref(), Some("m2"));
    assert_eq!(store.cursor("chan-1").unwrap(), None);

    store.advance_cursor("chan-1", "m9").unwrap();
    assert_eq!(store.cursor("chan-1").unwrap().as_deref(), Some("m9"));

    store
        .record_scan_start("scan-1", r#"["chan-1"]"#, 3600.0, 50)
        .unwrap();
    let running = store.scan("scan-1").unwrap().unwrap();
    assert_eq!(running.status, "running");
    assert_eq!(running.limit_count, 50);
    store
        .record_scan_complete("scan-1", "success", 3, 1, 1, None)
        .unwrap();
    let done = store.scan("scan-1").unwrap().unwrap();
    assert_eq!(done.status, "success");
    assert_eq!((done.scanned, done.missed, done.dispatched), (3, 1, 1));
    assert!(done.completed_at.is_some());
}

#[test]
fn ledger_prunes_rows_scans_and_cursors_older_than_retention() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteDiscordRecovery::open(dir.path());
    store.record_seen(&message("fresh"), "processing").unwrap();
    store
        .record_processing_complete("fresh", "success")
        .unwrap();
    let path = store.path();
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO discord_messages (message_id, status, updated_at)
                 VALUES ('old-message', 'responded', '2000-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO discord_recovery_scans
                    (scan_id, started_at, completed_at, status, channels, window_seconds, limit_count)
                 VALUES ('old-scan', '2000-01-01T00:00:00Z', '2000-01-01T00:00:00Z',
                         'success', '[]', 3600, 10)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO discord_recovery_cursors (channel_id, last_message_id, updated_at)
                 VALUES ('old-channel', '1', '2000-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
    }
    // Any ledger operation re-runs the retention prune.
    assert!(store.is_complete("fresh").unwrap());
    let connection = Connection::open(&path).unwrap();
    let old_messages: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM discord_messages WHERE message_id = 'old-message'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let old_scans: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM discord_recovery_scans WHERE scan_id = 'old-scan'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let old_cursors: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM discord_recovery_cursors WHERE channel_id = 'old-channel'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let fresh: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM discord_messages WHERE message_id = 'fresh'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!((old_messages, old_scans, old_cursors, fresh), (0, 0, 0, 1));
}
