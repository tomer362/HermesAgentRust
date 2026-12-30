use std::str::FromStr;

use hermes_contracts::SessionId;
use hermes_sqlite::{
    import_python_session, import_python_sessions, stored_system_prompt, stored_tool_pin,
    usage_analytics_report,
};
use rusqlite::{Connection, params};
use tempfile::TempDir;

type SidecarNumbers = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<Vec<u8>>,
);
type UsageSummaryRow = (String, String, String, i64, i64, i64, f64, Option<String>);

fn create_snapshot(path: &std::path::Path, rows: &[(i64, &str, Option<&str>)]) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL, parent_session_id TEXT, ended_at REAL);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 role TEXT NOT NULL,
                 content TEXT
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
}

fn add_session(path: &std::path::Path, id: &str, row_id: i64, content: &str) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "INSERT INTO sessions(id, source, started_at) VALUES (?1, 'tui', 2.0)",
            [id],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO messages(id, session_id, role, content) VALUES (?1, ?2, 'user', ?3)",
            params![row_id, id, content],
        )
        .unwrap();
}

#[test]
fn import_preserves_remaining_message_sidecars_and_columns() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(
        &source,
        &[(1, "user", Some("q")), (2, "assistant", Some("a"))],
    );
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN effect_disposition TEXT;
             ALTER TABLE messages ADD COLUMN platform_message_id TEXT;
             ALTER TABLE messages ADD COLUMN observed INTEGER;
             ALTER TABLE messages ADD COLUMN _compressed_summary INTEGER;
             ALTER TABLE messages ADD COLUMN compacted INTEGER;
             ALTER TABLE messages ADD COLUMN api_content TEXT;
             ALTER TABLE messages ADD COLUMN display_kind TEXT;
             ALTER TABLE messages ADD COLUMN display_metadata TEXT;
             ALTER TABLE messages ADD COLUMN display_identity BLOB;
             ALTER TABLE messages ADD COLUMN display_order INTEGER;
             ALTER TABLE messages ADD COLUMN message_uid TEXT;
             ALTER TABLE messages ADD COLUMN absorbed_message_uids TEXT;
             ALTER TABLE messages ADD COLUMN tool_call_uids TEXT;
             ALTER TABLE messages ADD COLUMN tool_call_uid TEXT;
             UPDATE messages SET
                 platform_message_id = 'platform-1', observed = 1, _compressed_summary = 1,
                 compacted = 0, api_content = 'api bytes', display_kind = 'steer',
                 display_metadata = '{\"withheld_prompt\":\"ask\"}',
                 display_identity = X'0102FE', display_order = 7,
                 message_uid = 'uid-1', absorbed_message_uids = '[\"a\",\"b\"]',
                 tool_call_uids = '{\"call\":\"uid\"}', tool_call_uid = 'tc-uid'
             WHERE id = 2;",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let texts: Vec<Option<String>> = connection
        .query_row(
            "SELECT platform_message_id, api_content, effect_disposition, display_kind, \
             display_metadata, message_uid, absorbed_message_uids, tool_call_uids, tool_call_uid \
             FROM messages WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
            [id.as_str()],
            |row| (0..9).map(|i| row.get(i)).collect(),
        )
        .unwrap();
    assert_eq!(
        texts,
        vec![
            Some("platform-1".to_owned()),
            Some("api bytes".to_owned()),
            None,
            Some("steer".to_owned()),
            Some("{\"withheld_prompt\":\"ask\"}".to_owned()),
            Some("uid-1".to_owned()),
            Some("[\"a\",\"b\"]".to_owned()),
            Some("{\"call\":\"uid\"}".to_owned()),
            Some("tc-uid".to_owned()),
        ]
    );
    let (observed, compressed, compacted, order, identity): SidecarNumbers = connection
        .query_row(
            "SELECT observed, _compressed_summary, compacted, display_order, display_identity \
             FROM messages WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
            [id.as_str()],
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
    assert_eq!(
        (observed, compressed, compacted, order, identity),
        (Some(1), Some(1), Some(0), Some(7), Some(vec![1, 2, 0xfe]))
    );
    let nulls: (Option<String>, Option<i64>, Option<Vec<u8>>) = connection
        .query_row(
            "SELECT platform_message_id, observed, display_identity FROM messages \
             WHERE session_id = ?1 ORDER BY sequence LIMIT 1",
            [id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(nulls, (None, None, None));
}

#[test]
fn malformed_remaining_message_sidecars_are_rejected_without_writing() {
    for (column, value, expected) in [
        ("observed", "2", "observed is not 0 or 1"),
        (
            "_compressed_summary",
            "-1",
            "_compressed_summary is not 0 or 1",
        ),
        ("compacted", "2", "compacted is not 0 or 1"),
        (
            "display_metadata",
            "'{broken'",
            "display_metadata is not valid JSON",
        ),
        (
            "absorbed_message_uids",
            "'{}'",
            "absorbed_message_uids is not a JSON array",
        ),
        (
            "tool_call_uids",
            "'{broken'",
            "tool_call_uids is not valid JSON",
        ),
        (
            "display_identity",
            "'not a blob'",
            "display_identity is not a BLOB",
        ),
        (
            "display_order",
            "'first'",
            "display_order is not an integer",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("q"))]);
        let connection = Connection::open(&source).unwrap();
        connection
            .execute_batch(&format!(
                "ALTER TABLE messages ADD COLUMN {column} TEXT;
                 UPDATE messages SET {column} = {value};"
            ))
            .unwrap();
        drop(connection);
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{column}: {error}");
        assert!(!root.join("sessions.sqlite3").exists(), "{column}");
    }
}

#[tokio::test]
async fn import_resolves_system_prompt_hash_and_tool_pin_from_system_prompts_table() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let prompt = "You are the imported pinned system prompt.";
    let pin = r#"{"version":"v1","tools":["todo_list"]}"#;
    let prompt_hash = "a".repeat(64);
    let pin_hash = "b".repeat(64);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE system_prompts (hash TEXT PRIMARY KEY, prompt TEXT NOT NULL);
             ALTER TABLE sessions ADD COLUMN system_prompt_hash TEXT;
             ALTER TABLE sessions ADD COLUMN tool_names TEXT;",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO system_prompts(hash, prompt) VALUES (?1, ?2), (?3, ?4)",
            params![prompt_hash, prompt, pin_hash, pin],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE sessions SET system_prompt_hash = ?1, tool_names = ?2",
            params![prompt_hash, pin_hash],
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_session(&source, &root, &id).unwrap();
    assert_eq!(
        stored_system_prompt(root.clone(), id.clone())
            .await
            .unwrap()
            .as_deref(),
        Some(prompt)
    );
    assert_eq!(
        stored_tool_pin(&root, id.as_str()).unwrap(),
        Some(serde_json::from_str(pin).unwrap())
    );
    let stored_hash: Option<String> = Connection::open(root.join("sessions.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT system_prompt_hash FROM session_metadata WHERE session_id = ?1",
            [id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_hash.as_deref(), Some(prompt_hash.as_str()));
}

#[test]
fn import_preserves_session_model_usage_rows_and_seeds_aggregate_usage() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    add_session(&source, "20260104_040506_cd34ef", 2, "second");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_model_usage (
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
             ALTER TABLE sessions ADD COLUMN model TEXT;
             ALTER TABLE sessions ADD COLUMN billing_provider TEXT;
             ALTER TABLE sessions ADD COLUMN billing_base_url TEXT;
             ALTER TABLE sessions ADD COLUMN input_tokens INTEGER;
             ALTER TABLE sessions ADD COLUMN output_tokens INTEGER;
             ALTER TABLE sessions ADD COLUMN api_call_count INTEGER;
             UPDATE sessions SET model = 'seed-model', billing_provider = 'anthropic',
                 billing_base_url = 'https://api.anthropic.com', input_tokens = 12,
                 output_tokens = 3, api_call_count = 1
                 WHERE id = '20260104_040506_cd34ef';",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_model_usage(session_id, model, billing_provider, billing_base_url, \
             billing_mode, task, api_call_count, input_tokens, output_tokens, cache_read_tokens, \
             cache_write_tokens, reasoning_tokens, estimated_cost_usd, actual_cost_usd, \
             cost_status, cost_source, first_seen, last_seen) \
             VALUES (?1, 'main-model', 'openrouter', 'https://openrouter.ai/api/v1', 'api', '', 3, \
             100, 20, 10, 5, 7, 0.25, 0.2, 'estimated', 'official_docs_snapshot', 100.0, 200.0), \
             (?1, 'aux-model', 'openrouter', 'https://openrouter.ai/api/v1', 'api', 'compression', 1, \
             50, 10, 0, 0, 0, 0.1, 0.0, 'estimated', 'official_docs_snapshot', 110.0, 210.0)",
            params!["20260103_040506_ab12cd"],
        )
        .unwrap();
    drop(connection);
    let first = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let second = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_sessions(&source, &root, &[first.clone(), second.clone()]).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT session_id, model, task, api_call_count, input_tokens, output_tokens, \
             estimated_cost_usd, cost_status FROM session_model_usage ORDER BY session_id, task, model",
        )
        .unwrap();
    let rows: Vec<UsageSummaryRow> = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                first.as_str().to_owned(),
                "main-model".to_owned(),
                String::new(),
                3,
                100,
                20,
                0.25,
                Some("estimated".to_owned()),
            ),
            (
                first.as_str().to_owned(),
                "aux-model".to_owned(),
                "compression".to_owned(),
                1,
                50,
                10,
                0.1,
                Some("estimated".to_owned()),
            ),
            (
                second.as_str().to_owned(),
                "seed-model".to_owned(),
                String::new(),
                1,
                12,
                3,
                0.0,
                None,
            ),
        ]
    );
    let report = usage_analytics_report(&root, u32::MAX, None).unwrap();
    assert!(
        report.by_model.iter().any(|row| row.model == "main-model"),
        "{:?}",
        report.by_model
    );
}

#[test]
fn malformed_session_model_usage_row_is_rejected_without_writing() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("q"))]);
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_model_usage (
                 session_id TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER DEFAULT 0
             );
             INSERT INTO session_model_usage(session_id, model, input_tokens)
                 VALUES ('20260103_040506_ab12cd', 'm', -5);",
        )
        .unwrap();
    drop(connection);
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    let error = import_python_session(&source, &root, &id)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("input_tokens is not a non-negative integer"),
        "{error}"
    );
    assert!(!root.join("sessions.sqlite3").exists());
}

#[test]
fn atomic_batch_preserves_lineage_and_breaks_cycles_at_closing_edge() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("a"))]);
    add_session(&source, "20260104_040506_cd34ef", 2, "b");
    add_session(&source, "20260105_040506_ef56ab", 3, "c");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "UPDATE sessions SET parent_session_id = '20260104_040506_cd34ef' \
                 WHERE id = '20260103_040506_ab12cd';
             UPDATE sessions SET parent_session_id = '20260103_040506_ab12cd' \
                 WHERE id = '20260104_040506_cd34ef';
             UPDATE sessions SET parent_session_id = 'dangling-parent' \
                 WHERE id = '20260105_040506_ef56ab';",
        )
        .unwrap();
    drop(connection);
    let a = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let b = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let c = SessionId::from_str("20260105_040506_ef56ab").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_sessions(&source, &root, &[a.clone(), b.clone(), c.clone()]).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let mut statement = connection
        .prepare("SELECT session_id, parent_session_id FROM session_metadata ORDER BY session_id")
        .unwrap();
    let parents: Vec<(String, Option<String>)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        parents,
        vec![
            (a.as_str().to_owned(), None),
            (b.as_str().to_owned(), Some(a.as_str().to_owned())),
            (c.as_str().to_owned(), Some("dangling-parent".to_owned())),
        ]
    );
}

#[test]
fn batch_validation_failure_leaves_no_usage_prompt_or_sidecar_rows() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("first"))]);
    add_session(&source, "20260104_040506_cd34ef", 2, "second");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE system_prompts (hash TEXT PRIMARY KEY, prompt TEXT NOT NULL);
             ALTER TABLE sessions ADD COLUMN system_prompt_hash TEXT;
             CREATE TABLE session_model_usage (session_id TEXT NOT NULL, model TEXT NOT NULL, input_tokens INTEGER);
             INSERT INTO session_model_usage VALUES ('20260103_040506_ab12cd', 'm', 5);
             ALTER TABLE messages ADD COLUMN display_metadata TEXT;
             UPDATE messages SET display_metadata = '{broken' WHERE session_id = '20260104_040506_cd34ef';",
        )
        .unwrap();
    drop(connection);
    let first = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let second = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let root = temp.path().join("rust-profile");
    assert!(import_python_sessions(&source, &root, &[first, second]).is_err());
    assert!(!root.join("sessions.sqlite3").exists());
}

#[test]
fn malformed_or_inactive_message_flags_fail_closed_before_writing() {
    for value in ["2", "'yes'"] {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("python-snapshot.sqlite3");
        create_snapshot(&source, &[(1, "user", Some("q"))]);
        Connection::open(&source)
            .unwrap()
            .execute_batch(&format!(
                "ALTER TABLE messages ADD COLUMN active INTEGER;
                 UPDATE messages SET active = {value};"
            ))
            .unwrap();
        let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
        let root = temp.path().join("rust-profile");
        let error = import_python_session(&source, &root, &id)
            .unwrap_err()
            .to_string();
        assert!(error.contains("active is not 0 or 1"), "{value}: {error}");
        assert!(!root.join("sessions.sqlite3").exists(), "{value}");
    }

    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("kept"))]);
    Connection::open(&source)
        .unwrap()
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN active INTEGER DEFAULT 1;
             INSERT INTO messages(id, session_id, role, content, active)
                 VALUES (2, '20260103_040506_ab12cd', 'assistant', 'rewound', 0);",
        )
        .unwrap();
    let id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let root = temp.path().join("rust-profile");
    assert_eq!(import_python_session(&source, &root, &id).unwrap(), 1);
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let contents: Vec<String> = connection
        .prepare("SELECT payload FROM messages WHERE session_id = ?1 ORDER BY sequence")
        .unwrap()
        .query_map([id.as_str()], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(contents.len(), 1);
    assert!(contents[0].contains("kept") && !contents[0].contains("rewound"));
}

#[test]
fn parent_ids_are_trimmed_self_edges_cleared_and_existing_cycles_detached() {
    let temp = TempDir::new().unwrap();
    let source = temp.path().join("python-snapshot.sqlite3");
    create_snapshot(&source, &[(1, "user", Some("a"))]);
    add_session(&source, "20260104_040506_cd34ef", 2, "b");
    Connection::open(&source)
        .unwrap()
        .execute_batch(
            "UPDATE sessions SET parent_session_id = '  spaced-parent  '
                 WHERE id = '20260103_040506_ab12cd';
             UPDATE sessions SET parent_session_id = '20260104_040506_cd34ef'
                 WHERE id = '20260104_040506_cd34ef';",
        )
        .unwrap();
    let a = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let b = SessionId::from_str("20260104_040506_cd34ef").unwrap();
    let root = temp.path().join("rust-profile");
    import_python_sessions(&source, &root, &[a.clone(), b.clone()]).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let parents: Vec<(String, Option<String>)> = connection
        .prepare("SELECT session_id, parent_session_id FROM session_metadata ORDER BY session_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        parents,
        vec![
            (a.as_str().to_owned(), Some("spaced-parent".to_owned())),
            (b.as_str().to_owned(), None),
        ]
    );

    // A second snapshot whose parent points back at the already-imported child closes a cycle
    // through the existing destination row; the imported edge is detached instead of stored.
    let second_source = temp.path().join("second.sqlite3");
    let second_connection = Connection::open(&second_source).unwrap();
    second_connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT, started_at REAL, parent_session_id TEXT);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
             INSERT INTO sessions(id, source, started_at, parent_session_id)
                 VALUES ('20260105_040506_ef56ab', 'cli', 3.0, '20260103_040506_ab12cd');
             INSERT INTO messages(id, session_id, role, content)
                 VALUES (1, '20260105_040506_ef56ab', 'user', 'cycle');",
        )
        .unwrap();
    drop(second_connection);
    // Make the existing child point at the session that is about to be imported.
    connection
        .execute(
            "UPDATE session_metadata SET parent_session_id = '20260105_040506_ef56ab' WHERE session_id = ?1",
            [a.as_str()],
        )
        .unwrap();
    drop(connection);
    let c = SessionId::from_str("20260105_040506_ef56ab").unwrap();
    import_python_session(&second_source, &root, &c).unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let stored: Option<String> = connection
        .query_row(
            "SELECT parent_session_id FROM session_metadata WHERE session_id = ?1",
            [c.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, None);
}
