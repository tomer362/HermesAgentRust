#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use rusqlite::Connection;
use tempfile::TempDir;

fn cli(state: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home);
    if cfg!(windows) {
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn seed_identity_state(profile: &Path) {
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE session_metadata (
                 session_id TEXT PRIMARY KEY,
                 profile_name TEXT,
                 session_key TEXT,
                 origin_json TEXT
             );
             INSERT INTO session_metadata VALUES (
                 'sess-1', 'work', 'agent:work:telegram:dm:42',
                 '{\"platform\":\"telegram\",\"profile\":\"work\"}'
             );",
        )
        .unwrap();
    drop(connection);
    let kanban = Connection::open(profile.join("kanban.db")).unwrap();
    kanban
        .execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, assignee TEXT);
             CREATE TABLE task_runs (id INTEGER PRIMARY KEY, profile TEXT);
             CREATE TABLE kanban_notify_subs (task_id TEXT PRIMARY KEY, notifier_profile TEXT);
             INSERT INTO tasks VALUES ('t1', 'work');
             INSERT INTO task_runs VALUES (1, 'work');
             INSERT INTO kanban_notify_subs VALUES ('t1', 'work');",
        )
        .unwrap();
}

#[test]
fn profile_rename_migrates_session_and_kanban_profile_identity() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "work", "--no-alias"])
            .status
            .success()
    );
    let work = state.join("profiles/work");
    seed_identity_state(&work);

    let renamed = cli(&state, &home, &["profile", "rename", "work", "job"]);
    assert!(renamed.status.success(), "{}", stdout(&renamed));
    let job = state.join("profiles/job");
    let connection = Connection::open(job.join("sessions.sqlite3")).unwrap();
    let (profile_name, key, origin): (String, String, String) = connection
        .query_row(
            "SELECT profile_name, session_key, origin_json FROM session_metadata WHERE session_id = 'sess-1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(profile_name, "job");
    assert_eq!(key, "agent:job:telegram:dm:42");
    let origin: serde_json::Value = serde_json::from_str(&origin).unwrap();
    assert_eq!(origin["profile"], "job");
    let kanban = Connection::open(job.join("kanban.db")).unwrap();
    assert_eq!(
        kanban
            .query_row("SELECT assignee FROM tasks WHERE id = 't1'", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
        "job"
    );
    assert_eq!(
        kanban
            .query_row(
                "SELECT notifier_profile FROM kanban_notify_subs WHERE task_id = 't1'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        "job"
    );
    let retry = cli(
        &state,
        &home,
        &["profile", "migrate-identity", "work", "job"],
    );
    assert!(retry.status.success(), "{}", stdout(&retry));
    assert!(
        stdout(&retry).contains("Session/routing identity migrated"),
        "{}",
        stdout(&retry)
    );
}

#[test]
fn clone_migrates_outdated_config_but_clone_all_preserves_it() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "work", "--no-alias"])
            .status
            .success()
    );
    let work = state.join("profiles/work");
    let old = "_config_version: 33\ndisplay:\n  personality: concise\nagent:\n  system_prompt: You are a concise assistant. Keep responses brief and to the point.\nmodel:\n  default: user/model\n  provider: openrouter\n";
    std::fs::write(work.join("config.yaml"), old).unwrap();

    let clone = cli(
        &state,
        &home,
        &[
            "profile",
            "create",
            "copy",
            "--clone-from",
            "work",
            "--no-alias",
        ],
    );
    assert!(clone.status.success(), "{}", stdout(&clone));
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(state.join("profiles/copy/config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["_config_version"], 56);
    assert_eq!(config["display"]["personality"], "");
    assert_eq!(config["agent"]["system_prompt"], "");

    let snapshot = cli(
        &state,
        &home,
        &[
            "profile",
            "create",
            "snap",
            "--clone-from",
            "work",
            "--clone-all",
            "--no-alias",
        ],
    );
    assert!(snapshot.status.success(), "{}", stdout(&snapshot));
    assert_eq!(
        std::fs::read_to_string(state.join("profiles/snap/config.yaml")).unwrap(),
        old
    );
}

#[test]
fn profile_import_migrates_outdated_config_and_excludes_saved_gateway_credentials() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "work", "--no-alias"])
            .status
            .success()
    );
    let work = state.join("profiles/work");
    let old = "_config_version: 33\ndisplay:\n  personality: concise\n";
    std::fs::write(work.join("config.yaml"), old).unwrap();
    std::fs::write(
        work.join("gateway-connections.json"),
        "{\"saved\":{\"token\":\"secret\"}}\n",
    )
    .unwrap();
    std::fs::write(work.join("gateway-connection-tokens.json"), "{}\n").unwrap();
    std::fs::write(work.join("backend_migration.json"), "{}\n").unwrap();
    std::fs::write(work.join("kanban.db"), "board").unwrap();
    let archive = temp.path().join("work.tar.gz");
    let exported = cli(
        &state,
        &home,
        &["profile", "export", "work", "-o", archive.to_str().unwrap()],
    );
    assert!(exported.status.success(), "{}", stdout(&exported));
    let imported = cli(
        &state,
        &home,
        &[
            "profile",
            "import",
            archive.to_str().unwrap(),
            "--name",
            "copy",
        ],
    );
    assert!(imported.status.success(), "{}", stdout(&imported));
    let copy = state.join("profiles/copy");
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(copy.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["_config_version"], 56);
    assert_eq!(config["display"]["personality"], "");
    assert!(!copy.join("gateway-connections.json").exists());
    assert!(!copy.join("gateway-connection-tokens.json").exists());
    assert!(!copy.join("backend_migration.json").exists());
    assert_eq!(
        std::fs::read_to_string(copy.join("kanban.db")).unwrap(),
        "board"
    );
}

#[test]
fn clone_sync_imports_copies_the_manifest_only_when_requested() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        cli(&state, &home, &["profile", "create", "work", "--no-alias"])
            .status
            .success()
    );
    let work = state.join("profiles/work");
    std::fs::write(work.join("import-sync.json"), "{\"version\":1}\n").unwrap();
    let plain = cli(
        &state,
        &home,
        &[
            "profile",
            "create",
            "plain",
            "--clone-from",
            "work",
            "--no-alias",
        ],
    );
    assert!(plain.status.success(), "{}", stdout(&plain));
    assert!(!state.join("profiles/plain/import-sync.json").exists());
    let synced = cli(
        &state,
        &home,
        &[
            "profile",
            "create",
            "synced",
            "--clone-from",
            "work",
            "--sync-imports",
            "--no-alias",
        ],
    );
    assert!(synced.status.success(), "{}", stdout(&synced));
    assert_eq!(
        std::fs::read_to_string(state.join("profiles/synced/import-sync.json")).unwrap(),
        "{\"version\":1}\n"
    );
    let invalid = cli(
        &state,
        &home,
        &[
            "profile",
            "create",
            "plain2",
            "--sync-imports",
            "--no-alias",
        ],
    );
    assert!(!invalid.status.success());
    assert!(
        stdout(&invalid).contains("--sync-imports requires --clone"),
        "{}",
        stdout(&invalid)
    );
}
