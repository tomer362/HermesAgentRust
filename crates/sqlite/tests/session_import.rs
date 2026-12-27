use std::str::FromStr;

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::{
    SqliteSession, import_python_session, import_python_sessions, read_python_session,
};
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn create_snapshot(path: &std::path::Path, rows: &[(i64, &str, Option<&str>)]) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL, parent_session_id TEXT, ended_at REAL);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 content TEXT,
                 tool_call_id TEXT,
                 tool_calls TEXT,
                 tool_name TEXT
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions(id, source, started_at) VALUES (?1, 'cli', 1.0)",
            ["20260103_040506_ab12cd"],
        )
        .unwrap();
    for (id, role, content) in rows {
        connection
            .execute(
                "INSERT INTO messages(id, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                params![id, "20260103_040506_ab12cd", role, content],
            )
            .unwrap();
    }
    let mode: String = connection
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
}

fn directory_entries(path: &std::path::Path) -> Vec<std::ffi::OsString> {
    let mut entries = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    entries.sort();
    entries
}

fn insert_python_row(
    path: &std::path::Path,
    id: i64,
    role: &str,
    content: Option<&str>,
    tool_call_id: Option<&str>,
    tool_calls: Option<&str>,
    tool_name: Option<&str>,
) {
    Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO messages(id, session_id, role, content, tool_call_id, tool_calls, tool_name) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                "20260103_040506_ab12cd",
                role,
                content,
                tool_call_id,
                tool_calls,
                tool_name
            ],
        )
        .unwrap();
}

fn add_snapshot_session(path: &std::path::Path, session_id: &str, row_id: i64, content: &str) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "INSERT INTO sessions(id, source, started_at) VALUES (?1, 'tui', 2.0)",
            [session_id],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO messages(id, session_id, role, content) VALUES (?1, ?2, 'user', ?3)",
            params![row_id, session_id, content],
        )
        .unwrap();
}

#[tokio::test]
async fn imports_ordered_text_with_exact_session_id_and_refuses_duplicates() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[
            (40, "assistant", Some("answer\nsecond line")),
            (12, "user", Some("  question δ  ")),
            (90, "assistant", Some("final")),
            (100, "user", Some("\0json:\"literal marker text\"")),
        ],
    );
    let source_bytes = std::fs::read(&source).unwrap();
    let source_entries = directory_entries(temp.path());
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let messages = read_python_session(&source, &id).unwrap();
    assert_eq!(
        messages,
        vec![
            Message::User {
                content: "  question δ  ".to_owned(),
            },
            Message::Assistant {
                reasoning: Vec::new(),
                content: "answer\nsecond line".to_owned(),
            },
            Message::Assistant {
                reasoning: Vec::new(),
                content: "final".to_owned(),
            },
            Message::User {
                content: "literal marker text".to_owned(),
            },
        ]
    );
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    assert_eq!(directory_entries(temp.path()), source_entries);

    let destination_root = temp.path().join("rust-profile");
    let mut destination = SqliteSession::open(destination_root.clone(), id.clone(), false)
        .await
        .unwrap();
    destination.append(&messages).await.unwrap();
    assert_eq!(destination.id(), &id);
    assert_eq!(destination.load().await.unwrap(), messages);
    drop(destination);

    let duplicate = SqliteSession::open(destination_root, id, false).await;
    assert!(duplicate.is_err());
    assert!(
        duplicate
            .err()
            .unwrap()
            .to_string()
            .contains("session ID already exists")
    );
}

#[test]
fn single_import_stores_typed_lineage_and_timestamps() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let parent = SessionId::from_str("20260102_030405_ef56ab").unwrap();
    Connection::open(&source)
        .unwrap()
        .execute(
            "UPDATE sessions SET parent_session_id = ?1, ended_at = ?2 WHERE id = ?3",
            params![parent.as_str(), 9.5, "20260103_040506_ab12cd"],
        )
        .unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 1);

    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let metadata: (Option<String>, Option<String>, Option<f64>, Option<f64>) = connection
        .query_row(
            "SELECT source, parent_session_id, started_at, ended_at FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        metadata,
        (
            Some("cli".to_owned()),
            Some(parent.to_string()),
            Some(1.0),
            Some(9.5)
        )
    );
    let message_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(message_count, 1);
}

#[test]
fn imports_native_archive_and_pin_flags_as_profile_metadata() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY, source TEXT, started_at REAL,
                 archived INTEGER NOT NULL DEFAULT 0,
                 auto_archived INTEGER NOT NULL DEFAULT 0,
                 pinned INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
                 role TEXT NOT NULL, content TEXT
             );
             INSERT INTO sessions(id, source, started_at, archived, auto_archived, pinned)
                 VALUES ('20260103_040506_ab12cd', 'cli', 1.0, 1, 1, 1);
             INSERT INTO messages(id, session_id, role, content)
                 VALUES (1, '20260103_040506_ab12cd', 'user', 'archived conversation');",
        )
        .unwrap();
    drop(connection);

    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 1);

    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let flags: (i64, i64, i64) = connection
        .query_row(
            "SELECT archived, auto_archived, pinned FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(flags, (1, 1, 1));
}

#[test]
fn snapshots_without_optional_metadata_columns_import_null_metadata() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("legacy-snapshot.sqlite3");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
             INSERT INTO sessions(id) VALUES ('20260103_040506_ab12cd');
             INSERT INTO messages(id, session_id, role, content)
                 VALUES (1, '20260103_040506_ab12cd', 'user', 'legacy text');",
        )
        .unwrap();
    drop(connection);

    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 1);
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let metadata: (Option<String>, Option<String>, Option<f64>, Option<f64>) = connection
        .query_row(
            "SELECT source, parent_session_id, started_at, ended_at FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(metadata, (None, None, None, None));
}

#[test]
fn malformed_wal_sidecar_does_not_mutate_source() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let sidecar = temp.path().join("python-snapshot.sqlite3-wal");
    std::fs::write(&sidecar, b"not a WAL marker").unwrap();
    let entries = directory_entries(temp.path());
    let bytes = [
        (source.clone(), std::fs::read(&source).unwrap()),
        (sidecar.clone(), std::fs::read(&sidecar).unwrap()),
    ];
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    // SQLite ignores an invalid WAL header and reads the main database; the copy is
    // isolated, so neither source file nor the directory changes.
    assert_eq!(
        read_python_session(&source, &id).unwrap(),
        vec![Message::User {
            content: "message".to_owned()
        }]
    );
    assert_eq!(directory_entries(temp.path()), entries);
    for (path, original) in bytes {
        assert_eq!(std::fs::read(path).unwrap(), original);
    }
}

#[tokio::test]
async fn wal_sidecar_snapshot_imports_committed_frames_without_mutating_source() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    let live = Connection::open(&source).unwrap();
    live.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL);
         CREATE TABLE messages (
             id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT
         );
         INSERT INTO sessions(id, source, started_at) VALUES ('20260103_040506_ab12cd', 'cli', 1.0);
         INSERT INTO messages(id, session_id, role, content)
             VALUES (1, '20260103_040506_ab12cd', 'user', 'from wal');",
    )
    .unwrap();
    let wal = temp.path().join("python-snapshot.sqlite3-wal");
    assert!(
        wal.exists(),
        "the committed frame must live in the WAL sidecar"
    );
    let entries = directory_entries(temp.path());
    let source_bytes = std::fs::read(&source).unwrap();
    let wal_bytes = std::fs::read(&wal).unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let messages = read_python_session(&source, &id).unwrap();
    assert_eq!(
        messages,
        vec![Message::User {
            content: "from wal".to_owned()
        }]
    );
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
    assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes);
    assert_eq!(directory_entries(temp.path()), entries);

    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 1);
    let session = SqliteSession::open(root, id, true).await.unwrap();
    assert_eq!(
        session.load().await.unwrap(),
        vec![Message::User {
            content: "from wal".to_owned()
        }]
    );
    drop(live);
}

#[cfg(unix)]
#[test]
fn snapshot_open_resolves_symlinked_parent_but_refuses_final_symlink() {
    use std::os::unix::fs::symlink;

    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let parent_link = temp.path().join("parent-link");
    symlink(temp.path(), &parent_link).unwrap();
    let via_parent_link = parent_link.join("python-snapshot.sqlite3");
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let messages = read_python_session(&via_parent_link, &id).unwrap();
    assert_eq!(
        messages,
        vec![Message::User {
            content: "message".to_owned()
        }]
    );

    let final_link = temp.path().join("final-link.sqlite3");
    symlink(&source, &final_link).unwrap();
    let error = read_python_session(&final_link, &id).unwrap_err();
    assert!(error.to_string().contains("regular file"));
}

#[test]
fn unsupported_rows_fail_before_any_destination_write() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[
            (12, "user", Some("keep me")),
            (13, "tool", Some("not text-only")),
        ],
    );
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let error = read_python_session(&source, &id).unwrap_err();
    assert!(error.to_string().contains("orphaned Python tool result"));
    assert!(!temp.path().join("rust-profile").exists());
}

#[test]
fn imports_completed_tool_batch_and_adjacent_results() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(10, "user", Some("question"))]);
    let calls = serde_json::json!([
        {"id":"call-a","type":"function","function":{"name":"lookup","arguments":"{\"q\":\"δ\",\"limit\":2}"}},
        {"id":"call-b","type":"function","function":{"name":"summarize","arguments":"{\"style\":\"short\"}"}}
    ]).to_string();
    insert_python_row(
        &source,
        20,
        "assistant",
        Some("I am checking both sources."),
        None,
        Some(&calls),
        None,
    );
    insert_python_row(
        &source,
        30,
        "tool",
        Some("summary result"),
        Some("call-b"),
        None,
        Some("summarize"),
    );
    insert_python_row(
        &source,
        40,
        "tool",
        Some("lookup result"),
        Some("call-a"),
        None,
        Some("lookup"),
    );

    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let messages = read_python_session(&source, &id).unwrap();
    assert_eq!(
        messages,
        vec![
            Message::User {
                content: "question".to_owned()
            },
            Message::AssistantToolCalls {
                reasoning: Vec::new(),
                calls: vec![
                    hermes_contracts::ToolCall {
                        id: "call-a".to_owned(),
                        name: "lookup".to_owned(),
                        arguments: serde_json::json!({"q":"δ", "limit":2}),
                    },
                    hermes_contracts::ToolCall {
                        id: "call-b".to_owned(),
                        name: "summarize".to_owned(),
                        arguments: serde_json::json!({"style":"short"}),
                    },
                ],
                content: Some("I am checking both sources.".to_owned()),
            },
            Message::Tool {
                tool_call_id: "call-b".to_owned(),
                content: "summary result".to_owned(),
                effect_disposition: None,
            },
            Message::Tool {
                tool_call_id: "call-a".to_owned(),
                content: "lookup result".to_owned(),
                effect_disposition: None,
            },
        ]
    );
}

#[test]
fn pending_and_malformed_tool_batches_are_refused() {
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    for (filename, calls, expected_error) in [
        (
            "pending.sqlite3",
            r#"[{"id":"call-pending","type":"function","function":{"name":"lookup","arguments":"{}"}}]"#,
            "pending Python tool-call batch",
        ),
        (
            "malformed.sqlite3",
            r#"[{"id":"call-bad","type":"function","function":{"name":"lookup","arguments":"{broken"}}]"#,
            "invalid arguments JSON",
        ),
        (
            "unsupported-type.sqlite3",
            r#"[{"id":"call-bad","function":{"name":"lookup","arguments":"{}"}}]"#,
            "unsupported Python tool-call type",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join(filename);
        create_snapshot(&source, &[]);
        insert_python_row(&source, 10, "assistant", None, None, Some(calls), None);
        let error = read_python_session(&source, &id).unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error}");
        assert!(!temp.path().join("rust-profile").exists());
    }
}

#[tokio::test]
async fn import_renders_multimodal_python_content_and_placeholders() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[
            (
                12,
                "user",
                Some(
                    "\0json:[{\"type\":\"text\",\"text\":\"look\"},{\"type\":\"image_url\",\"image_url\":{\"url\":\"data:image/png;base64,AAAA\"}},{\"type\":\"input_audio\",\"input_audio\":{\"data\":\"AAAA\"}},{\"type\":\"document\",\"source\":{\"type\":\"base64\",\"media_type\":\"application/pdf\",\"data\":\"AAAA\"}}]",
                ),
            ),
            (
                20,
                "assistant",
                Some(
                    "\0json:{\"_multimodal\":true,\"content\":[{\"type\":\"text\",\"text\":\"result text\"},{\"type\":\"image\"}],\"text_summary\":\"tool summary\"}",
                ),
            ),
            (
                30,
                "user",
                Some("\0json:[{\"type\":\"text\",\"text\":\"see\"},{\"type\":\"image\"}]"),
            ),
            (
                40,
                "assistant",
                Some("\0json:{\"_multimodal\":true,\"content\":[{\"type\":\"image\"}]}"),
            ),
            (
                50,
                "user",
                Some("literal [image] [audio] [document] markers"),
            ),
        ],
    );
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let messages = read_python_session(&source, &id).unwrap();
    assert_eq!(
        messages,
        vec![
            Message::User {
                content: "look\n[image]\n[audio]\n[document]".to_owned(),
            },
            Message::Assistant {
                content: "tool summary".to_owned(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: "see\n[image]".to_owned(),
            },
            Message::Assistant {
                content: "[multimodal tool result]".to_owned(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: "literal [image] [audio] [document] markers".to_owned(),
            },
        ]
    );
    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 5);
    let stored = SqliteSession::open(root, id, true)
        .await
        .unwrap()
        .load()
        .await
        .unwrap();
    assert_eq!(stored, messages);
}

#[tokio::test]
async fn imports_multiple_sessions_atomically_and_keeps_profiles_independent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(10, "user", Some("first session"))]);
    add_snapshot_session(&source, "20260104_040506_cd34ef", 20, "second session");
    let first_id = "20260103_040506_ab12cd";
    let second_id = "20260104_040506_cd34ef";
    Connection::open(&source)
        .unwrap()
        .execute_batch(
            "UPDATE sessions SET parent_session_id = 'parent-id', ended_at = 3.5 WHERE id = '20260103_040506_ab12cd';
             UPDATE sessions SET parent_session_id = '20260103_040506_ab12cd', ended_at = 4.5 WHERE id = '20260104_040506_cd34ef';",
        )
        .unwrap();
    let ids = [
        SessionId::from_str(first_id).unwrap(),
        SessionId::from_str(second_id).unwrap(),
    ];

    for profile in ["profile-a", "profile-b"] {
        let root = temp.path().join(profile);
        let imported = import_python_sessions(&source, &root, &ids).unwrap();
        assert_eq!(imported, vec![(ids[0].clone(), 1), (ids[1].clone(), 1)]);
        let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
        let first_metadata: (Option<String>, Option<String>, Option<f64>, Option<f64>) = connection
            .query_row(
                "SELECT source, parent_session_id, started_at, ended_at FROM session_metadata WHERE session_id = ?1",
                [ids[0].as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        let second_metadata: (Option<String>, Option<String>, Option<f64>, Option<f64>) = connection
            .query_row(
                "SELECT source, parent_session_id, started_at, ended_at FROM session_metadata WHERE session_id = ?1",
                [ids[1].as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            first_metadata,
            (
                Some("cli".to_owned()),
                Some("parent-id".to_owned()),
                Some(1.0),
                Some(3.5)
            )
        );
        assert_eq!(
            second_metadata,
            (
                Some("tui".to_owned()),
                Some(first_id.to_owned()),
                Some(2.0),
                Some(4.5)
            )
        );
        for (id, expected) in ids.iter().zip(["first session", "second session"]) {
            let session = SqliteSession::open(root.clone(), id.clone(), true)
                .await
                .unwrap();
            assert_eq!(
                session.load().await.unwrap(),
                vec![Message::User {
                    content: expected.to_owned()
                }]
            );
        }
    }
}

#[tokio::test]
async fn missing_or_duplicate_destination_session_leaves_batch_unimported() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(10, "user", Some("first session"))]);
    add_snapshot_session(&source, "20260104_040506_cd34ef", 20, "second session");
    let first = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let second = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let missing = SessionId::from_str("20260105_040506_ef56ab").unwrap();

    let untouched = temp.path().join("untouched");
    assert!(import_python_sessions(&source, &untouched, &[first.clone(), missing]).is_err());
    assert!(!untouched.exists());

    let destination_root = temp.path().join("collision");
    let mut existing = SqliteSession::open(destination_root.clone(), second.clone(), false)
        .await
        .unwrap();
    existing
        .append(&[Message::User {
            content: "keep existing".to_owned(),
        }])
        .await
        .unwrap();
    drop(existing);
    let error =
        import_python_sessions(&source, &destination_root, &[first.clone(), second.clone()])
            .unwrap_err();
    assert!(error.to_string().contains("session ID already exists"));
    let connection = Connection::open(destination_root.join("sessions.sqlite3")).unwrap();
    let first_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [first.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let second_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [second.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first_count, 0);
    assert_eq!(second_count, 1);
}

#[test]
fn failed_batch_insert_rolls_back_every_selected_session() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(10, "user", Some("first session"))]);
    add_snapshot_session(&source, "20260104_040506_cd34ef", 20, "second session");
    let first = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let second = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let destination_root = temp.path().join("rollback");
    std::fs::create_dir_all(&destination_root).unwrap();
    let connection = Connection::open(destination_root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                sequence INTEGER PRIMARY KEY,
                session_id TEXT NOT NULL,
                payload TEXT NOT NULL
             );
             CREATE TABLE started_tools (
                session_id TEXT PRIMARY KEY NOT NULL,
                call_id TEXT NOT NULL
             );
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY NOT NULL,
                parent_session_id TEXT,
                started_at REAL,
                ended_at REAL
             );
             CREATE TRIGGER reject_second BEFORE INSERT ON messages
             WHEN NEW.session_id = '20260104_040506_cd34ef'
             BEGIN SELECT RAISE(ABORT, 'injected batch failure'); END;",
        )
        .unwrap();
    drop(connection);

    let error =
        import_python_sessions(&source, &destination_root, &[first.clone(), second.clone()])
            .unwrap_err();
    assert!(error.to_string().contains("injected batch failure"));
    let connection = Connection::open(destination_root.join("sessions.sqlite3")).unwrap();
    for id in [&first, &second] {
        let metadata_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM session_metadata WHERE session_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(metadata_count, 0);
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn import_preserves_title_model_end_reason_and_token_counters() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN title TEXT;
             ALTER TABLE sessions ADD COLUMN model TEXT;
             ALTER TABLE sessions ADD COLUMN end_reason TEXT;
             ALTER TABLE sessions ADD COLUMN input_tokens INTEGER DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN output_tokens INTEGER DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN cache_read_tokens INTEGER DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN cache_write_tokens INTEGER DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN reasoning_tokens INTEGER DEFAULT 0;
             UPDATE sessions SET title = 'Título δ', model = 'm-1', end_reason = 'done',
                 input_tokens = 11, output_tokens = 22, cache_read_tokens = 33,
                 cache_write_tokens = 44, reasoning_tokens = 55;",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let row: (String, String, String, Vec<i64>) = connection
        .query_row(
            "SELECT title, model, end_reason, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    (3..8).map(|i| row.get(i)).collect::<Result<_, _>>()?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "Título δ".into(),
            "m-1".into(),
            "done".into(),
            vec![11, 22, 33, 44, 55]
        )
    );
}

#[test]
fn import_preserves_valid_model_config_json_and_rejects_non_objects() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN model_config TEXT;
             UPDATE sessions SET model_config = '{\"_branched_from\":\"parent-δ\",\"settings\":{\"temperature\":0.25}}';",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let config: Option<String> = Connection::open(root.join("sessions.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        config.as_deref(),
        Some("{\"_branched_from\":\"parent-δ\",\"settings\":{\"temperature\":0.25}}")
    );

    for malformed in ["{broken", "[1]", "{\"temperature\":1e309}"] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(12, "user", Some("message"))]);
        Connection::open(&source)
            .unwrap()
            .execute_batch(&format!(
                "ALTER TABLE sessions ADD COLUMN model_config TEXT;
                 UPDATE sessions SET model_config = '{malformed}';"
            ))
            .unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("model_config is not a JSON object")
        );
        assert!(!root.join("sessions.sqlite3").exists());
    }
}

#[test]
fn legacy_destination_table_gains_new_metadata_columns() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(12, "user", Some("message"))]);
    let root = temp.path().join("rust-profile");
    std::fs::create_dir_all(&root).unwrap();
    Connection::open(root.join("sessions.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY NOT NULL, source TEXT, \
             parent_session_id TEXT, started_at REAL, ended_at REAL);",
        )
        .unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let title: Option<String> = connection
        .query_row("SELECT title FROM session_metadata", [], |row| row.get(0))
        .unwrap();
    assert_eq!(title, None);
}

const MESSAGE_METADATA_COLUMNS: &str = "ALTER TABLE messages ADD COLUMN timestamp REAL;
     ALTER TABLE messages ADD COLUMN token_count INTEGER;
     ALTER TABLE messages ADD COLUMN finish_reason TEXT;
     ALTER TABLE messages ADD COLUMN reasoning TEXT;
     ALTER TABLE messages ADD COLUMN reasoning_content TEXT;
     ALTER TABLE messages ADD COLUMN reasoning_details TEXT;";

type MessageMetadataRow = (
    Option<f64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn imported_message_metadata(root: &std::path::Path) -> Vec<MessageMetadataRow> {
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT timestamp, token_count, finish_reason, reasoning, reasoning_content, \
             reasoning_details FROM messages ORDER BY sequence",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn import_preserves_message_metadata_and_absent_values() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("q")), (2, "assistant", Some("a"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch(MESSAGE_METADATA_COLUMNS).unwrap();
    connection
        .execute_batch(
            "UPDATE messages SET timestamp = 1700000000.25 WHERE id = 1;
             UPDATE messages SET timestamp = 1700000001, token_count = 42,
                 finish_reason = 'stop', reasoning = 'think δ', reasoning_content = 'rc',
                 reasoning_details = '[{\"type\":\"summary\",\"text\":\"x\"}]' WHERE id = 2;",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    assert_eq!(
        imported_message_metadata(&root),
        vec![
            (Some(1_700_000_000.25), None, None, None, None, None),
            (
                Some(1_700_000_001.0),
                Some(42),
                Some("stop".into()),
                Some("think δ".into()),
                Some("rc".into()),
                Some("[{\"type\":\"summary\",\"text\":\"x\"}]".into()),
            ),
        ]
    );
}

#[test]
fn import_without_message_metadata_columns_stores_nulls() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    assert_eq!(
        imported_message_metadata(&root),
        vec![(None, None, None, None, None, None)]
    );
}

#[test]
fn legacy_destination_messages_table_gains_metadata_columns() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let root = temp.path().join("rust-profile");
    std::fs::create_dir_all(&root).unwrap();
    Connection::open(root.join("sessions.sqlite3"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, \
             payload TEXT NOT NULL);",
        )
        .unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    import_python_session(&source, &root, &id).unwrap();
    assert_eq!(imported_message_metadata(&root).len(), 1);
}

#[test]
fn malformed_message_metadata_is_rejected_without_writing() {
    let cases = [
        (
            "timestamp = 'yesterday'",
            "row 1: timestamp is not a finite number",
        ),
        (
            "token_count = -3",
            "row 1: token_count is not a non-negative integer",
        ),
        (
            "token_count = 1.5",
            "row 1: token_count is not a non-negative integer",
        ),
        ("finish_reason = x'41'", "row 1: finish_reason is not text"),
        ("reasoning = x'00'", "row 1: reasoning is not text"),
        (
            "reasoning_details = '{broken'",
            "row 1: reasoning_details is not valid JSON",
        ),
    ];
    for (assignment, expected) in cases {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("q"))]);
        let connection = Connection::open(&source).unwrap();
        connection.execute_batch(MESSAGE_METADATA_COLUMNS).unwrap();
        connection
            .execute_batch(&format!("UPDATE messages SET {assignment} WHERE id = 1;"))
            .unwrap();
        drop(connection);
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id).unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "{assignment}: {error}"
        );
        assert!(!root.join("sessions.sqlite3").exists(), "{assignment}");
    }
}

const FULL_SESSION_COLUMNS: &str = "ALTER TABLE sessions ADD COLUMN estimated_cost_usd REAL;
     ALTER TABLE sessions ADD COLUMN actual_cost_usd REAL;
     ALTER TABLE sessions ADD COLUMN cost_status TEXT;
     ALTER TABLE sessions ADD COLUMN cost_source TEXT;
     ALTER TABLE sessions ADD COLUMN pricing_version TEXT;
     ALTER TABLE sessions ADD COLUMN billing_provider TEXT;
     ALTER TABLE sessions ADD COLUMN billing_base_url TEXT;
     ALTER TABLE sessions ADD COLUMN billing_mode TEXT;
     ALTER TABLE sessions ADD COLUMN api_call_count INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN input_tokens INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN cwd TEXT;
     ALTER TABLE sessions ADD COLUMN git_branch TEXT;
     ALTER TABLE sessions ADD COLUMN git_repo_root TEXT;
     ALTER TABLE sessions ADD COLUMN user_id TEXT;
     ALTER TABLE sessions ADD COLUMN session_key TEXT;
     ALTER TABLE sessions ADD COLUMN chat_id TEXT;
     ALTER TABLE sessions ADD COLUMN chat_type TEXT;
     ALTER TABLE sessions ADD COLUMN thread_id TEXT;
     ALTER TABLE sessions ADD COLUMN display_name TEXT;
     ALTER TABLE sessions ADD COLUMN origin_json TEXT;";

#[test]
fn import_preserves_cost_billing_workspace_origin_and_derived_counts() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("hi")), (2, "assistant", Some("yo"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch(FULL_SESSION_COLUMNS).unwrap();
    connection
        .execute_batch(
            "UPDATE sessions SET estimated_cost_usd = 0.125, actual_cost_usd = 0.5,
                 cost_status = 'estimated', cost_source = 'official_docs_snapshot',
                 pricing_version = 'v9', billing_provider = 'anthropic',
                 billing_base_url = 'https://api.anthropic.com', billing_mode = 'api',
                 api_call_count = 7, input_tokens = 100, cwd = '/work/é',
                 git_branch = 'main', git_repo_root = '/work', user_id = 'u1',
                 session_key = 'agent:main:tg:1', chat_id = 'c1', chat_type = 'dm',
                 thread_id = 't1', display_name = 'Ann',
                 origin_json = '{\"platform\":\"telegram\"}';",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let floats: (f64, f64) = connection
        .query_row(
            "SELECT estimated_cost_usd, actual_cost_usd FROM session_metadata",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(floats, (0.125, 0.5));
    let texts: Vec<String> = connection
        .query_row(
            "SELECT cost_status, cost_source, pricing_version, billing_provider, billing_base_url, \
             billing_mode, cwd, git_branch, git_repo_root, user_id, session_key, chat_id, chat_type, \
             thread_id, display_name, origin_json FROM session_metadata",
            [],
            |row| (0..16).map(|i| row.get(i)).collect(),
        )
        .unwrap();
    assert_eq!(
        texts,
        [
            "estimated",
            "official_docs_snapshot",
            "v9",
            "anthropic",
            "https://api.anthropic.com",
            "api",
            "/work/é",
            "main",
            "/work",
            "u1",
            "agent:main:tg:1",
            "c1",
            "dm",
            "t1",
            "Ann",
            "{\"platform\":\"telegram\"}"
        ]
    );
    let counts: (i64, i64, i64, i64) = connection
        .query_row(
            "SELECT api_call_count, input_tokens, message_count, tool_call_count \
             FROM session_metadata",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (7, 100, 2, 0));
}

#[test]
fn import_counts_tool_calls_and_leaves_absent_columns_null() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("go"))]);
    insert_python_row(
        &source,
        2,
        "assistant",
        None,
        None,
        Some(
            r#"[{"id":"c1","type":"function","function":{"name":"t","arguments":"{}"}},{"id":"c2","type":"function","function":{"name":"t","arguments":"{}"}}]"#,
        ),
        None,
    );
    insert_python_row(&source, 3, "tool", Some("r1"), Some("c1"), None, Some("t"));
    insert_python_row(&source, 4, "tool", Some("r2"), Some("c2"), None, Some("t"));
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let row: (i64, i64, Option<f64>, Option<String>, Option<i64>) = connection
        .query_row(
            "SELECT message_count, tool_call_count, estimated_cost_usd, cwd, api_call_count \
             FROM session_metadata",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row, (4, 2, None, None, None));
}

#[test]
fn malformed_session_columns_are_rejected_naming_session_and_column() {
    for (update_sql, expected) in [
        (
            "UPDATE sessions SET api_call_count = -1",
            "api_call_count is not a non-negative integer",
        ),
        (
            "UPDATE sessions SET estimated_cost_usd = 'free'",
            "estimated_cost_usd is not a finite number",
        ),
        ("UPDATE sessions SET cwd = X'0102'", "cwd is not text"),
        (
            "UPDATE sessions SET origin_json = '{nope'",
            "origin_json is not valid JSON",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("hi"))]);
        let connection = Connection::open(&source).unwrap();
        connection.execute_batch(FULL_SESSION_COLUMNS).unwrap();
        connection.execute_batch(update_sql).unwrap();
        drop(connection);
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(expected) && error.contains("20260103_040506_ab12cd"),
            "{error}"
        );
        assert!(!root.join("sessions.sqlite3").exists(), "{update_sql}");
    }
}

#[tokio::test]
async fn import_maps_reasoning_columns_into_replayed_assistant_messages() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("q")), (2, "assistant", Some("a"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch(MESSAGE_METADATA_COLUMNS).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN codex_reasoning_items TEXT;
             UPDATE messages SET reasoning = 'r', reasoning_content = '',
                 reasoning_details = '[{\"type\":\"thinking\",\"thinking\":\"t\",\"signature\":\"s\"}]',
                 codex_reasoning_items = '[{\"type\":\"reasoning\",\"encrypted_content\":\"blob\"}]'
             WHERE id = 2;",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let session = SqliteSession::open(root, id, true).await.unwrap();
    let messages = session.load().await.unwrap();
    let Message::Assistant { reasoning, .. } = &messages[1] else {
        panic!("expected assistant message");
    };
    assert_eq!(
        reasoning,
        &vec![
            serde_json::json!({
                "type": hermes_sqlite::IMPORTED_REASONING_TYPE,
                "reasoning": "r", "reasoning_content": "",
                "reasoning_details": [{"type":"thinking","thinking":"t","signature":"s"}],
            }),
            serde_json::json!({"type":"reasoning","encrypted_content":"blob"}),
        ]
    );
    assert!(matches!(&messages[0], Message::User { .. }));
}

#[test]
fn import_rejects_non_array_codex_reasoning_items() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN codex_reasoning_items TEXT;
             UPDATE messages SET codex_reasoning_items = '{}' WHERE id = 1;",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let error = import_python_session(&source, &temp.path().join("p"), &id).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("row 1: codex_reasoning_items is not a JSON array"),
        "{error}"
    );
}

#[tokio::test]
async fn import_preserves_the_python_system_prompt_and_pins_first_writer_wins() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("hi")), (2, "assistant", Some("yo"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN system_prompt TEXT;
             UPDATE sessions SET system_prompt = 'You are Hermes.\nModel: m';",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();

    let stored = hermes_sqlite::stored_system_prompt(root.clone(), id.clone())
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("You are Hermes.\nModel: m"));
    // A later pin never replaces the imported prompt.
    let pinned = hermes_sqlite::pin_system_prompt(root, id, "rebuilt".to_owned())
        .await
        .unwrap();
    assert_eq!(pinned, "You are Hermes.\nModel: m");
}

#[tokio::test]
async fn import_without_a_system_prompt_stores_none_and_empty_counts_as_absent() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("hi")), (2, "assistant", Some("yo"))],
    );
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    assert_eq!(
        hermes_sqlite::stored_system_prompt(root.clone(), id.clone())
            .await
            .unwrap(),
        None
    );
    // An empty stored prompt counts as absent, so the next build replaces it.
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute("UPDATE session_metadata SET system_prompt = ''", [])
        .unwrap();
    drop(connection);
    assert_eq!(
        hermes_sqlite::pin_system_prompt(root.clone(), id.clone(), "fresh".to_owned())
            .await
            .unwrap(),
        "fresh"
    );
    assert_eq!(
        hermes_sqlite::stored_system_prompt(root, id)
            .await
            .unwrap()
            .as_deref(),
        Some("fresh")
    );
}

#[tokio::test]
async fn import_preserves_message_sidecars_and_bedrock_issuer_stamp() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("q")), (2, "assistant", Some("a"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch(MESSAGE_METADATA_COLUMNS).unwrap();
    let details = r#"[{"type":"thinking","thinking":"t","signature":"s"},{"type":"bedrock.native_assistant","model":"us.anthropic.claude-sonnet-4-6"}]"#;
    let ordered =
        r#"[{"type":"thinking","thinking":"t","signature":"s"},{"type":"text","text":"a"}]"#;
    let message_items = r#"[{"id":"msg_1","type":"message","role":"assistant","phase":"final_answer","status":"completed","content":[{"type":"output_text","text":"a"}]}]"#;
    connection
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN codex_message_items TEXT;
             ALTER TABLE messages ADD COLUMN anthropic_content_blocks TEXT;
             ALTER TABLE messages ADD COLUMN codex_reasoning_items TEXT;",
        )
        .unwrap();
    connection
        .execute(
            "UPDATE messages SET reasoning_details = ?1, codex_reasoning_items = ?2,
                 codex_message_items = ?3, anthropic_content_blocks = ?4 WHERE id = 2",
            params![
                details,
                r#"[{"type":"reasoning","encrypted_content":"blob"}]"#,
                message_items,
                ordered
            ],
        )
        .unwrap();
    drop(connection);

    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let stored: (Option<String>, Option<String>) = connection
        .query_row(
            "SELECT codex_message_items, anthropic_content_blocks FROM messages \
             WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        (Some(message_items.to_owned()), Some(ordered.to_owned()))
    );
    drop(connection);

    let session = SqliteSession::open(root, id, true).await.unwrap();
    let messages = session.load().await.unwrap();
    let Message::Assistant { reasoning, .. } = &messages[1] else {
        panic!("expected assistant message");
    };
    let carrier = reasoning
        .iter()
        .find(|item| item["type"] == hermes_sqlite::IMPORTED_REASONING_TYPE)
        .expect("imported reasoning carrier");
    assert_eq!(
        carrier["anthropic_content_blocks"],
        serde_json::from_str::<serde_json::Value>(ordered).unwrap()
    );
    assert_eq!(
        carrier["codex_message_items"],
        serde_json::from_str::<serde_json::Value>(message_items).unwrap()
    );
    assert_eq!(
        carrier["reasoning_details"][1],
        serde_json::json!({
            "type": "bedrock.native_assistant",
            "model": "us.anthropic.claude-sonnet-4-6"
        })
    );
}

#[test]
fn malformed_message_sidecars_are_rejected_without_writing() {
    for (column, expected) in [
        (
            "codex_message_items",
            "row 1: codex_message_items is not a JSON array",
        ),
        (
            "anthropic_content_blocks",
            "row 1: anthropic_content_blocks is not a JSON array",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("q"))]);
        let connection = Connection::open(&source).unwrap();
        connection
            .execute_batch(&format!(
                "ALTER TABLE messages ADD COLUMN {column} TEXT;
                 UPDATE messages SET {column} = '{{\"not\":\"an array\"}}' WHERE id = 1;"
            ))
            .unwrap();
        drop(connection);
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!root.join("sessions.sqlite3").exists());
    }
}

const SESSION_STATE_COLUMNS: &str = "ALTER TABLE sessions ADD COLUMN created_source TEXT;
     ALTER TABLE sessions ADD COLUMN expiry_finalized INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN runtime_revision INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN runtime_generation INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN git_metadata_generation INTEGER DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN title_source TEXT;
     ALTER TABLE sessions ADD COLUMN last_activity_at REAL;
     ALTER TABLE sessions ADD COLUMN last_activity_description TEXT;
     ALTER TABLE sessions ADD COLUMN last_activity_provenance TEXT;
     ALTER TABLE sessions ADD COLUMN handoff_state TEXT;
     ALTER TABLE sessions ADD COLUMN handoff_platform TEXT;
     ALTER TABLE sessions ADD COLUMN handoff_error TEXT;
     ALTER TABLE sessions ADD COLUMN compression_failure_cooldown_until REAL;
     ALTER TABLE sessions ADD COLUMN compression_failure_error TEXT;
     ALTER TABLE sessions ADD COLUMN compression_fallback_streak INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN compression_ineffective_count INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN compression_recovery_deadline REAL;
     ALTER TABLE sessions ADD COLUMN compression_overload_streak INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN profile_name TEXT;
     ALTER TABLE sessions ADD COLUMN transport_profile TEXT;
     ALTER TABLE sessions ADD COLUMN rewind_count INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN last_read_at REAL;
     ALTER TABLE sessions ADD COLUMN tool_names TEXT;
     ALTER TABLE sessions ADD COLUMN transcript_revision INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN prompt_cache_clock TEXT;";

#[test]
fn import_preserves_activity_compression_and_remaining_session_state() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch(SESSION_STATE_COLUMNS).unwrap();
    connection
        .execute_batch(
            "UPDATE sessions SET
                 created_source = 'cli', expiry_finalized = 1,
                 runtime_revision = 7, runtime_generation = 3, git_metadata_generation = 2,
                 title_source = 'user', last_activity_at = 1700000100.5,
                 last_activity_description = 'thinking δ', last_activity_provenance = 'runtime',
                 handoff_state = 'pending', handoff_platform = 'telegram', handoff_error = 'timeout',
                 compression_failure_cooldown_until = 1700000200.25,
                 compression_failure_error = 'overloaded',
                 compression_fallback_streak = 4, compression_ineffective_count = 2,
                 compression_recovery_deadline = 1700000300.75,
                 compression_overload_streak = 5,
                 profile_name = 'coder', transport_profile = 'custom',
                 rewind_count = 6, hidden = 1, last_read_at = 1700000400.0,
                 tool_names = '[\"terminal\",\"file\"]', transcript_revision = 9,
                 prompt_cache_clock = '{\"epoch\":2}';",
        )
        .unwrap();
    drop(connection);

    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let texts: Vec<Option<String>> = connection
        .query_row(
            "SELECT created_source, title_source, last_activity_description, \
             last_activity_provenance, handoff_state, handoff_platform, handoff_error, \
             compression_failure_error, profile_name, transport_profile, tool_names, \
             prompt_cache_clock FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| (0..12).map(|index| row.get(index)).collect(),
        )
        .unwrap();
    assert_eq!(
        texts,
        [
            Some("cli".to_owned()),
            Some("user".to_owned()),
            Some("thinking δ".to_owned()),
            Some("runtime".to_owned()),
            Some("pending".to_owned()),
            Some("telegram".to_owned()),
            Some("timeout".to_owned()),
            Some("overloaded".to_owned()),
            Some("coder".to_owned()),
            Some("custom".to_owned()),
            Some("[\"terminal\",\"file\"]".to_owned()),
            Some("{\"epoch\":2}".to_owned()),
        ]
    );
    let reals: Vec<Option<f64>> = connection
        .query_row(
            "SELECT last_activity_at, compression_failure_cooldown_until, \
             compression_recovery_deadline, last_read_at FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| (0..4).map(|index| row.get(index)).collect(),
        )
        .unwrap();
    assert_eq!(
        reals,
        [
            Some(1_700_000_100.5),
            Some(1_700_000_200.25),
            Some(1_700_000_300.75),
            Some(1_700_000_400.0),
        ]
    );
    let counts: Vec<i64> = connection
        .query_row(
            "SELECT runtime_revision, runtime_generation, git_metadata_generation, \
             compression_fallback_streak, compression_ineffective_count, \
             compression_overload_streak, rewind_count, transcript_revision \
             FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| (0..8).map(|index| row.get(index)).collect(),
        )
        .unwrap();
    assert_eq!(counts, [7, 3, 2, 4, 2, 5, 6, 9]);
    let flags: (i64, i64, i64) = connection
        .query_row(
            "SELECT expiry_finalized, hidden, pinned FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(flags, (1, 1, 0));
}

#[test]
fn malformed_activity_and_compression_columns_are_rejected_without_writing() {
    for (assignment, expected) in [
        (
            "compression_fallback_streak = -1",
            "compression_fallback_streak is not a non-negative integer",
        ),
        (
            "compression_failure_cooldown_until = 'soon'",
            "compression_failure_cooldown_until is not a finite number",
        ),
        ("hidden = 2", "hidden is not 0 or 1"),
        ("handoff_state = X'01'", "handoff_state is not text"),
    ] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("q"))]);
        let connection = Connection::open(&source).unwrap();
        connection.execute_batch(SESSION_STATE_COLUMNS).unwrap();
        connection
            .execute_batch(&format!("UPDATE sessions SET {assignment};"))
            .unwrap();
        drop(connection);
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(expected) && error.contains("20260103_040506_ab12cd"),
            "{error}"
        );
        assert!(!root.join("sessions.sqlite3").exists());
    }
}
