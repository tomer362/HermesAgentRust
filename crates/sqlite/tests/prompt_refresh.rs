#![forbid(unsafe_code)]

use hermes_contracts::SessionId;
use hermes_sqlite::{
    SqliteSession, applied_prompt_epoch, compression_tip, count_sessions_with_stored_prompt,
    import_python_session, pin_session_tool_pin, pin_system_prompt, prompt_refresh_epoch,
    request_prompt_refresh, stamp_prompt_epoch, stored_session_tool_pin, stored_tool_pin,
    write_tool_pin,
};
use serde_json::json;

fn profile() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn id(text: &str) -> SessionId {
    text.parse().unwrap()
}

#[tokio::test]
async fn refresh_epochs_share_one_profile_counter_and_read_session_or_profile_requests() {
    let temporary = profile();
    let root = temporary.path();
    assert_eq!(prompt_refresh_epoch(root, "a").unwrap(), 0);
    assert_eq!(applied_prompt_epoch(root, "a").unwrap(), 0);
    assert_eq!(request_prompt_refresh(root, None).unwrap(), 1);
    assert_eq!(
        (
            prompt_refresh_epoch(root, "a").unwrap(),
            prompt_refresh_epoch(root, "b").unwrap()
        ),
        (1, 1)
    );
    assert_eq!(request_prompt_refresh(root, Some("a")).unwrap(), 2);
    assert_eq!(
        (
            prompt_refresh_epoch(root, "a").unwrap(),
            prompt_refresh_epoch(root, "b").unwrap()
        ),
        (2, 1)
    );
    assert_eq!(request_prompt_refresh(root, None).unwrap(), 3);
    assert_eq!(
        (
            prompt_refresh_epoch(root, "a").unwrap(),
            prompt_refresh_epoch(root, "b").unwrap()
        ),
        (3, 3)
    );
    assert_eq!(request_prompt_refresh(root, Some("b")).unwrap(), 4);
    assert_eq!(request_prompt_refresh(root, Some("b")).unwrap(), 5);
    assert_eq!(prompt_refresh_epoch(root, "absent").unwrap(), 3);

    pin_system_prompt(root.to_path_buf(), id("a"), "stored a".to_owned())
        .await
        .unwrap();
    assert_eq!(count_sessions_with_stored_prompt(root).unwrap(), 1);
    stamp_prompt_epoch(root, "a", 5, Some("refreshed a")).unwrap();
    assert_eq!(applied_prompt_epoch(root, "a").unwrap(), 5);
    assert_eq!(
        hermes_sqlite::stored_system_prompt(root.to_path_buf(), id("a"))
            .await
            .unwrap()
            .as_deref(),
        Some("refreshed a")
    );
    // Another profile has its own epoch counter.
    let other = profile();
    assert_eq!(prompt_refresh_epoch(other.path(), "a").unwrap(), 0);
    assert_eq!(request_prompt_refresh(other.path(), None).unwrap(), 1);
}

#[tokio::test]
async fn compression_tip_resolves_the_live_child() {
    let temporary = profile();
    let root = temporary.path();
    for name in ["root", "tip", "branch"] {
        pin_system_prompt(root.to_path_buf(), id(name), format!("prompt {name}"))
            .await
            .unwrap();
    }
    {
        let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET end_reason = 'compression' WHERE session_id = 'root'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET parent_session_id = 'root' WHERE session_id = 'tip'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET parent_session_id = 'root', model_config = '{\"_branched_from\":\"root\"}' WHERE session_id = 'branch'",
                [],
            )
            .unwrap();
    }
    assert_eq!(compression_tip(root, "root").unwrap(), "tip");
    assert_eq!(compression_tip(root, "tip").unwrap(), "tip");
}

#[tokio::test]
async fn a_stamped_tool_pin_and_prompt_epoch_leave_a_new_session_openable() {
    let temporary = profile();
    let root = temporary.path();
    let session_id = id("new-session");
    let pin = json!({"version": "0.1.0", "tools": [{"type":"function","function":{"name":"todo_list","description":"x","parameters":{}}}]});
    pin_session_tool_pin(root.to_path_buf(), session_id.clone(), pin.clone())
        .await
        .unwrap();
    stamp_prompt_epoch(root, "new-session", 1, Some("fresh prompt")).unwrap();
    assert_eq!(
        stored_session_tool_pin(root.to_path_buf(), session_id.clone())
            .await
            .unwrap(),
        Some(pin.clone())
    );
    SqliteSession::open(root.to_path_buf(), session_id, false)
        .await
        .expect("bare pin/epoch row is reusable by a new session");
}

#[test]
fn tool_pin_reads_json_objects_and_arrays_and_ignores_swept_hashes() {
    let temporary = profile();
    let root = temporary.path();
    let pin = json!({"version": "v", "tools": ["todo_list"]});
    write_tool_pin(root, "s1", &pin).unwrap();
    assert_eq!(stored_tool_pin(root, "s1").unwrap(), Some(pin));
    let legacy = json!(["todo_list"]);
    write_tool_pin(root, "s2", &legacy).unwrap();
    assert_eq!(stored_tool_pin(root, "s2").unwrap(), Some(legacy));
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET tool_names = ? WHERE session_id = 's2'",
            ["ab".repeat(32)],
        )
        .unwrap();
    assert_eq!(stored_tool_pin(root, "s2").unwrap(), None);
    // An older store without the column reads as absent rather than failing.
    let old = tempfile::tempdir().unwrap();
    let connection = rusqlite::Connection::open(old.path().join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, source TEXT);
             INSERT INTO session_metadata VALUES ('old', 'cli');",
        )
        .unwrap();
    assert_eq!(stored_tool_pin(old.path(), "old").unwrap(), None);
}

#[test]
fn write_tool_pin_migrates_a_legacy_metadata_table() {
    let temporary = profile();
    let root = temporary.path();
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, source TEXT);
             INSERT INTO session_metadata VALUES ('legacy', 'cli');",
        )
        .unwrap();
    let pin = json!({"version": "v", "tools": []});
    write_tool_pin(root, "legacy", &pin).unwrap();
    assert_eq!(stored_tool_pin(root, "legacy").unwrap(), Some(pin));
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM session_metadata", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn import_preserves_a_python_tools_pin() {
    let temporary = profile();
    let root = temporary.path();
    let source = root.join("python.sqlite3");
    let pin = json!({"version": "v", "tools": ["todo_list"]});
    let connection = rusqlite::Connection::open(&source).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL, tool_names TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT);
             INSERT INTO sessions VALUES ('20260103_040506_ab12cd', 'cli', 1.0, '{}');
             INSERT INTO messages(session_id, role, content) VALUES ('20260103_040506_ab12cd', 'user', 'hi');",
            pin
        ))
        .unwrap();
    drop(connection);
    let destination = root.join("profile");
    let session_id: SessionId = "20260103_040506_ab12cd".parse().unwrap();
    import_python_session(&source, &destination, &session_id).unwrap();
    assert_eq!(
        stored_tool_pin(&destination, session_id.as_str()).unwrap(),
        Some(pin)
    );
}
