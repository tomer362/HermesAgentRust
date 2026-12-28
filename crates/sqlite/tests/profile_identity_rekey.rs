use hermes_sqlite::{purge_profile_identity, rekey_profile_identity};
use rusqlite::Connection;
use tempfile::TempDir;

fn seed_sessions(root: &std::path::Path) {
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (
                 session_id TEXT PRIMARY KEY,
                 profile_name TEXT,
                 session_key TEXT,
                 origin_json TEXT
             );
             CREATE TABLE delivery_ledger (
                 id TEXT PRIMARY KEY,
                 adapter_profile TEXT,
                 session_key TEXT
             );
             CREATE TABLE gateway_admissions (
                 seq INTEGER PRIMARY KEY,
                 session_key TEXT NOT NULL
             );
             CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT);

             INSERT INTO session_metadata VALUES
                 ('old', 'oldname', 'agent:oldname:feishu:dm:chatA',
                  '{\"platform\":\"feishu\",\"profile\":\"oldname\",\"chat_id\":\"chatA\"}'),
                 ('other', 'keepme', 'agent:keepme:feishu:dm:chatB',
                  '{\"platform\":\"feishu\",\"profile\":\"keepme\"}');
             INSERT INTO delivery_ledger VALUES
                 ('ob1', 'oldname', 'agent:oldname:feishu:dm:chatA'),
                 ('ob2', 'keepme', 'agent:keepme:feishu:dm:chatB');
             INSERT INTO gateway_admissions VALUES
                 (1, 'agent:oldname:feishu:dm:chatA'),
                 (2, 'agent:keepme:feishu:dm:chatB');
             INSERT INTO state_meta VALUES
                 ('gateway.local_policy.v1:old', '{\"route\":\"agent:oldname:feishu:dm:chatA\",\"entry\":{\"session_key\":\"agent:oldname:feishu:dm:chatA\",\"origin\":{\"profile\":\"oldname\"}}}'),
                 ('prompt_refresh.epoch', '3');",
        )
        .unwrap();
}

fn seed_kanban(root: &std::path::Path) {
    let boards = root.join("kanban").join("boards").join("alpha");
    std::fs::create_dir_all(&boards).unwrap();
    let connection = Connection::open(boards.join("kanban.db")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, assignee TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, profile TEXT);
             CREATE TABLE kanban_notify_subs (task_id TEXT PRIMARY KEY, notifier_profile TEXT);
             INSERT INTO tasks VALUES ('t1', 'oldname'), ('t2', 'keepme');
             INSERT INTO task_runs VALUES (1, 'oldname'), (2, 'keepme');
             INSERT INTO kanban_notify_subs VALUES ('t1', 'oldname'), ('t2', 'keepme');",
        )
        .unwrap();
}

#[test]
fn rekey_rewrites_session_routing_delivery_and_kanban_identity_without_touching_bystanders() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    seed_sessions(root);
    seed_kanban(root);

    let counts = rekey_profile_identity(root, "oldname", "newname").unwrap();
    assert_eq!(counts.sessions_profile_name, 1);
    assert_eq!(counts.sessions_session_key, 1);
    assert_eq!(counts.sessions_origin_json, 1);
    assert_eq!(counts.delivery_ledger_adapter_profile, 1);
    assert_eq!(counts.delivery_ledger_session_key, 1);
    assert_eq!(counts.gateway_admissions_session_key, 1);
    assert_eq!(counts.kanban_task_runs_profile, 1);
    assert_eq!(counts.kanban_tasks_assignee, 1);
    assert_eq!(counts.kanban_notify_notifier_profile, 1);

    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    let (profile, key, origin): (String, String, String) = connection
        .query_row(
            "SELECT profile_name, session_key, origin_json FROM session_metadata WHERE session_id = 'old'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(profile, "newname");
    assert_eq!(key, "agent:newname:feishu:dm:chatA");
    let origin: serde_json::Value = serde_json::from_str(&origin).unwrap();
    assert_eq!(origin["profile"], "newname");
    assert_eq!(origin["chat_id"], "chatA");
    let other: (String, String, String) = connection
        .query_row(
            "SELECT profile_name, session_key, origin_json FROM session_metadata WHERE session_id = 'other'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(other.0, "keepme");
    assert_eq!(other.1, "agent:keepme:feishu:dm:chatB");
    assert_eq!(
        connection
            .query_row(
                "SELECT adapter_profile FROM delivery_ledger WHERE id = 'ob1'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "newname"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT session_key FROM gateway_admissions WHERE seq = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "agent:newname:feishu:dm:chatA"
    );
    let receipt: String = connection
        .query_row(
            "SELECT value FROM state_meta WHERE key = 'gateway.local_policy.v1:old'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt["route"], "agent:newname:feishu:dm:chatA");
    assert_eq!(
        receipt["entry"]["session_key"],
        "agent:newname:feishu:dm:chatA"
    );
    assert_eq!(receipt["entry"]["origin"]["profile"], "newname");
    assert_eq!(
        connection
            .query_row(
                "SELECT value FROM state_meta WHERE key = 'prompt_refresh.epoch'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "3"
    );

    let kanban = Connection::open(root.join("kanban/boards/alpha/kanban.db")).unwrap();
    assert_eq!(
        kanban
            .query_row("SELECT assignee FROM tasks WHERE id = 't1'", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        "newname"
    );
    assert_eq!(
        kanban
            .query_row("SELECT assignee FROM tasks WHERE id = 't2'", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        "keepme"
    );
    assert_eq!(
        kanban
            .query_row("SELECT profile FROM task_runs WHERE id = 1", [], |row| {
                row.get::<_, String>(0)
            },)
            .unwrap(),
        "newname"
    );

    let again = rekey_profile_identity(root, "oldname", "newname").unwrap();
    assert_eq!(again, Default::default());
    assert_eq!(
        rekey_profile_identity(root, " ", "newname").unwrap(),
        Default::default()
    );
    assert_eq!(
        rekey_profile_identity(root, "oldname", "oldname").unwrap(),
        Default::default()
    );
}

#[test]
fn underscore_profile_names_are_matched_literally_not_as_like_wildcards() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, profile_name TEXT, session_key TEXT);
             INSERT INTO session_metadata VALUES
                 ('literal', 'foo_bar', 'agent:foo_bar:telegram:dm:a'),
                 ('bystander', 'fooXbar', 'agent:fooXbar:telegram:dm:b');",
        )
        .unwrap();
    drop(connection);
    rekey_profile_identity(root, "foo_bar", "renamed").unwrap();
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT session_key FROM session_metadata WHERE session_id = 'literal'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "agent:renamed:telegram:dm:a"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT session_key FROM session_metadata WHERE session_id = 'bystander'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "agent:fooXbar:telegram:dm:b"
    );
}

#[test]
fn purge_abandons_deliveries_cancels_admissions_and_removes_receipts_but_keeps_sessions() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    seed_sessions(root);
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE delivery_ledger ADD COLUMN state TEXT NOT NULL DEFAULT 'pending';
             UPDATE delivery_ledger SET state = 'pending';
             ALTER TABLE gateway_admissions ADD COLUMN status TEXT NOT NULL DEFAULT 'queued';
             UPDATE gateway_admissions SET status = 'queued';",
        )
        .unwrap();
    drop(connection);
    let counts = purge_profile_identity(root, "oldname").unwrap();
    assert_eq!(counts.delivery_ledger_abandoned, 1);
    assert_eq!(counts.gateway_admissions_cancelled, 1);
    assert_eq!(counts.state_meta_removed, 1);
    let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT state FROM delivery_ledger WHERE id = 'ob1'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "abandoned"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT state FROM delivery_ledger WHERE id = 'ob2'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "pending"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT status FROM gateway_admissions WHERE seq = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "cancelled"
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM session_metadata WHERE session_id = 'old'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM state_meta WHERE key = 'gateway.local_policy.v1:old'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        0
    );
}
