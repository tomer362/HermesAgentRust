//! Store-layer behavior the CLI features build on: ID reuse rules, listing filters, private
//! backups, read-only reports and shared deletion.

#[cfg(unix)]
use std::fs;
use std::path::{Path, PathBuf};

use hermes_contracts::SessionId;
use hermes_sqlite::{
    SessionFilters, SqliteSession, delete_session_records, insights_report, list_sessions,
    pin_system_prompt, session_stats,
};
#[cfg(unix)]
use hermes_sqlite::{clean_stale_tool_call_markers, snapshot_database};
use rusqlite::Connection;

fn root() -> (tempfile::TempDir, PathBuf) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    (temporary, root)
}

fn db(root: &Path) -> Connection {
    Connection::open(root.join("sessions.sqlite3")).unwrap()
}

fn id(text: &str) -> SessionId {
    SessionId::try_from(text.to_owned()).unwrap()
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn a_new_open_reuses_only_the_row_pin_system_prompt_stamped() {
    let (_keep, root) = root();
    let stamped = id("stamped");
    pin_system_prompt(root.clone(), stamped.clone(), "prompt".into())
        .await
        .unwrap();
    SqliteSession::open(root.clone(), stamped, false)
        .await
        .expect("a bare stamped row is reusable");

    let titled = id("titled");
    let session = SqliteSession::open(root.clone(), titled.clone(), false)
        .await
        .unwrap();
    session.set_title("Mine".into()).await.unwrap();
    drop(session);
    let error = SqliteSession::open(root.clone(), titled.clone(), false)
        .await
        .err()
        .expect("a titled session's ID is taken");
    assert!(error.to_string().contains("already exists"), "{error}");
    // Resuming a metadata-only session succeeds (upstream get_session finds the row).
    SqliteSession::open(root.clone(), titled, true)
        .await
        .unwrap();
    assert!(
        SqliteSession::open(root, id("missing"), true)
            .await
            .is_err(),
        "resuming an unknown ID fails"
    );
}

fn seed_listing(root: &Path) {
    let connection = db(root);
    connection
        .execute_batch(
            "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL);
             CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, source TEXT, started_at REAL,
               ended_at REAL, cwd TEXT, message_count INTEGER, cost_status TEXT);",
        )
        .unwrap();
    for index in 0..30 {
        let cwd = if index == 0 {
            "/work/needle"
        } else {
            "/work/other"
        };
        connection
            .execute(
                "INSERT INTO session_metadata VALUES (?1, NULL, ?2, NULL, ?3, 1, NULL)",
                rusqlite::params![format!("s{index:02}"), 1_000.0 + f64::from(index), cwd],
            )
            .unwrap();
    }
}

#[test]
fn the_workspace_filter_applies_before_the_limit_and_zero_means_no_rows() {
    let (_keep, root) = root();
    seed_listing(&root);
    // The matching session is the oldest of 30; a post-LIMIT filter would miss it.
    let hits = list_sessions(
        &root,
        &SessionFilters {
            limit: 5,
            workspace: Some("NEEDLE".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s00");
    let none = list_sessions(
        &root,
        &SessionFilters {
            limit: 0,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(none.is_empty());
    let error = list_sessions(
        &root,
        &SessionFilters {
            min_cost: Some(f64::NAN),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("finite"), "{error}");
    // Values are bound, not spliced: a quote in a filter is just data.
    let quoted = list_sessions(
        &root,
        &SessionFilters {
            cwd: Some("x' OR '1'='1".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(quoted.is_empty());
}

#[test]
fn a_null_source_counts_as_cli_in_stats_list_and_insights() {
    let (_keep, root) = root();
    seed_listing(&root);
    let listed = list_sessions(
        &root,
        &SessionFilters {
            limit: 100,
            source: Some("cli".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(listed.len(), 30);
    let stats = session_stats(&root).unwrap();
    assert_eq!(stats.sources, vec![("cli".to_owned(), 30)]);
    let report = insights_report(&root, 36_500, Some("cli")).unwrap();
    assert_eq!(report.overview.total_sessions, 30);
}

#[tokio::test]
async fn deleting_records_skips_tables_an_older_store_lacks() {
    let (_keep, root) = root();
    let connection = db(&root);
    connection
        .execute_batch(
            "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL);
             INSERT INTO messages(session_id, payload) VALUES ('gone', '{}'), ('kept', '{}');",
        )
        .unwrap();
    drop(connection);
    delete_session_records(&root, "gone").unwrap();
    let remaining: i64 = db(&root)
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 1);
}

#[cfg(unix)]
#[tokio::test]
async fn snapshots_and_marker_backups_are_owner_only_and_reports_do_not_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let (_keep, root) = root();
    let session = SqliteSession::open(root.clone(), id("one"), false)
        .await
        .unwrap();
    drop(session);
    let database = root.join("sessions.sqlite3");
    let snapshot = root.join("snapshot.db");
    snapshot_database(&database, &snapshot).unwrap();
    assert_eq!(mode(&snapshot), 0o600);

    db(&root)
        .execute(
            "INSERT INTO messages(session_id, payload) VALUES ('one', ?1)",
            [r#"{"role":"assistant_tool_calls","content":"[memory]"}"#],
        )
        .unwrap();
    let purge = clean_stale_tool_call_markers(&root, false, true).unwrap();
    assert_eq!(purge.rows_affected, 1);
    let backup = PathBuf::from(purge.backup_path.unwrap());
    assert_eq!(mode(&backup), 0o600);

    // Read-only reports never create or chmod the store.
    fs::set_permissions(&database, fs::Permissions::from_mode(0o644)).unwrap();
    insights_report(&root, 0, None).unwrap();
    snapshot_database(&database, &root.join("second.db")).unwrap();
    assert_eq!(
        mode(&database),
        0o644,
        "report/snapshot source must not be chmodded"
    );
    let (_other, empty) = self::root();
    insights_report(&empty, 0, None).unwrap();
    assert!(!empty.join("sessions.sqlite3").exists());
}
