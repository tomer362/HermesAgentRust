use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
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

fn cli_with_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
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

async fn session(profile: &Path, id: &str) -> SessionId {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "delete me".into(),
        }])
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn delete_removes_the_session_with_confirmation() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "delete-1").await;

    let refused = cli_with_stdin(&state, &["sessions", "delete", "delete-1"], "no\n");
    assert!(refused.status.success());
    assert!(stdout(&refused).contains("Cancelled."));
    let listed = cli(&state, &["sessions", "list", "--all"]);
    assert!(stdout(&listed).contains("delete-1"));

    let deleted = cli(&state, &["sessions", "delete", "delete-1", "--yes"]);
    assert!(
        deleted.status.success(),
        "{}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    assert!(stdout(&deleted).contains("Deleted session 'delete-1'."));
    let listed = cli(&state, &["sessions", "list", "--all"]);
    assert!(!stdout(&listed).contains("delete-1"));
}

#[tokio::test]
async fn delete_resolves_prefixes_and_reports_missing_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "delete-2-abc").await;

    let prefix = cli(&state, &["sessions", "delete", "delete-2", "--yes"]);
    assert!(prefix.status.success());
    assert!(stdout(&prefix).contains("delete-2-abc"));

    let missing = cli(&state, &["sessions", "delete", "nope", "--yes"]);
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("No session 'nope'. Run: hermes sessions list"));
}

#[tokio::test]
async fn deleting_a_pinned_session_warns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "delete-pinned").await;
    let pinned = cli(&state, &["sessions", "pin", "delete-pinned"]);
    assert!(pinned.status.success());
    let deleted = cli(&state, &["sessions", "delete", "delete-pinned", "--yes"]);
    assert!(deleted.status.success());
    let text = stdout(&deleted);
    assert!(
        text.contains("Warning: deleting a pinned session"),
        "{text}"
    );
    assert!(text.contains("Deleted session 'delete-pinned'."), "{text}");
}

#[tokio::test]
async fn deletes_a_metadata_only_session() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT, sequence INTEGER NOT NULL, timestamp REAL
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL,
            message_count INTEGER NOT NULL DEFAULT 0
         );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES('meta-only','cli','Metadata only',1.0,0)",
            [],
        )
        .unwrap();
    drop(connection);

    let output = cli(&state, &["sessions", "delete", "meta-only", "--yes"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("Deleted session 'meta-only'"),
        "{}",
        stdout(&output)
    );
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    let remaining: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM session_metadata WHERE session_id='meta-only'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}
