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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

async fn store(profile: &Path) -> PathBuf {
    let id: SessionId = "storage-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id, false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "hello".to_owned(),
        }])
        .await
        .unwrap();
    profile.join("sessions.sqlite3")
}

#[tokio::test]
async fn compact_layout_reports_nothing_to_do() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let _store = store(&profile).await;

    let output = cli(
        &state,
        &["sessions", "optimize-storage", "--no-vacuum", "--yes"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        stdout(&output).trim(),
        "Search index is already on the compact layout \u{2014} nothing to do."
    );
}

#[tokio::test]
async fn expanded_fts_layout_and_missing_store_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let path = store(&profile).await;

    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("CREATE TABLE messages_fts (id INTEGER PRIMARY KEY);")
        .unwrap();
    drop(connection);
    let expanded = cli(&state, &["sessions", "optimize-storage"]);
    assert_eq!(expanded.status.code(), Some(1));
    assert!(
        stdout(&expanded).contains("FTS storage optimization is not ported"),
        "{}",
        stdout(&expanded)
    );

    std::fs::remove_file(&path).unwrap();
    let missing = cli(&state, &["sessions", "optimize-storage"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stdout(&missing).contains("Session database not found"),
        "{}",
        stdout(&missing)
    );
}
