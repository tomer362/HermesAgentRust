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
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

async fn session(profile: &Path, id: &str) {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id, false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "journal".into(),
        }])
        .await
        .unwrap();
}

fn journal_mode(path: &Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
        .unwrap()
}

#[tokio::test]
async fn switches_between_wal_and_delete() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "journal-1").await;
    let db = profile.join("sessions.sqlite3");

    let wal = cli(&state, &["sessions", "set-journal-mode", "wal"]);
    assert!(
        wal.status.success(),
        "{}",
        String::from_utf8_lossy(&wal.stderr)
    );
    assert!(stdout(&wal).contains("Journal mode: wal"));
    assert_eq!(journal_mode(&db), "wal");

    let delete = cli(&state, &["sessions", "set-journal-mode", "delete"]);
    assert!(delete.status.success());
    assert!(stdout(&delete).contains("Journal mode: delete"));
    assert_eq!(journal_mode(&db), "delete");
}

#[test]
fn custom_store_and_missing_store_are_handled() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let other = temporary.path().join("other.db");
    Connection::open(&other)
        .unwrap()
        .execute_batch("CREATE TABLE t (x INTEGER);")
        .unwrap();

    let output = cli(
        &state,
        &[
            "sessions",
            "set-journal-mode",
            "wal",
            "--db",
            other.to_str().unwrap(),
        ],
    );
    assert!(output.status.success());
    assert_eq!(journal_mode(&other), "wal");

    let missing = cli(&state, &["sessions", "set-journal-mode", "wal"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("store not found"));

    let invalid = cli(&state, &["sessions", "set-journal-mode", "nope"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid value"));
}

#[test]
fn sidecars_and_non_sqlite_files_are_refused() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let db = profile.join("sessions.sqlite3");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE t (x INTEGER);")
        .unwrap();
    std::fs::write(profile.join("sessions.sqlite3-wal"), b"pending").unwrap();

    let refused = cli(&state, &["sessions", "set-journal-mode", "wal"]);
    assert!(!refused.status.success());
    let text = String::from_utf8_lossy(&refused.stderr);
    assert!(text.contains("active SQLite -wal sidecar"), "{text}");
    assert!(text.contains("--force"), "{text}");

    let forced = cli(&state, &["sessions", "set-journal-mode", "wal", "--force"]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert!(stdout(&forced).contains("Journal mode: wal"));

    let invalid = temporary.path().join("not-a-db.sqlite3");
    std::fs::write(&invalid, b"not sqlite at all").unwrap();
    let output = cli(
        &state,
        &[
            "sessions",
            "set-journal-mode",
            "delete",
            "--db",
            invalid.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("not a SQLite database"));
}
