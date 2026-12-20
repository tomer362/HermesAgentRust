#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::Connection;
use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

async fn broken_store(profile: &Path) -> PathBuf {
    let id: SessionId = "repair-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id, false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "hello".to_owned(),
        }])
        .await
        .unwrap();
    drop(session);
    let path = profile.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("DROP TABLE session_metadata;")
        .unwrap();
    drop(connection);
    // The store opens with NOFOLLOW, so hand back the symlink-free path (macOS `/var` is one).
    profile.canonicalize().unwrap().join("sessions.sqlite3")
}

fn backups(profile: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(profile)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("sessions.sqlite3.bak-"))
        })
        .collect()
}

#[tokio::test]
async fn repair_initializes_missing_schema_and_takes_a_backup() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let path = broken_store(&profile).await;
    assert!(
        hermes_sqlite::session_store_health(&path)
            .unwrap()
            .is_some()
    );

    let output = cli(&state, &["sessions", "repair"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("Repaired the session-store schema."),
        "{text}"
    );
    assert!(text.contains("backup:"), "{text}");
    assert_eq!(backups(&profile).len(), 1);
    assert!(
        hermes_sqlite::session_store_health(&path)
            .unwrap()
            .is_none()
    );

    let again = cli(&state, &["sessions", "repair"]);
    assert!(again.status.success());
    assert!(
        stdout(&again).contains("opens cleanly"),
        "{}",
        stdout(&again)
    );
}

#[tokio::test]
async fn check_only_refuses_and_no_backup_skips_the_copy() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let _path = broken_store(&profile).await;

    let checked = cli(&state, &["sessions", "repair", "--check-only"]);
    assert_eq!(checked.status.code(), Some(1));
    assert!(
        stdout(&checked).contains("does not open cleanly"),
        "{}",
        stdout(&checked)
    );
    assert!(backups(&profile).is_empty());

    let repaired = cli(&state, &["sessions", "repair", "--no-backup"]);
    assert!(repaired.status.success(), "{}", stderr(&repaired));
    assert!(
        stdout(&repaired).contains("Repaired the session-store schema."),
        "{}",
        stdout(&repaired)
    );
    assert!(backups(&profile).is_empty());
}

#[tokio::test]
async fn corrupt_stores_keep_the_backup_and_fail() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let path = profile.join("sessions.sqlite3");
    std::fs::write(&path, b"not a sqlite database").unwrap();

    let output = cli(&state, &["sessions", "repair"]);
    assert_eq!(output.status.code(), Some(1));
    let text = stdout(&output);
    assert!(
        text.contains("Could not rebuild the session store"),
        "{text}"
    );
    assert!(text.contains("backup:"), "{text}");
    assert_eq!(backups(&profile).len(), 1);
}
