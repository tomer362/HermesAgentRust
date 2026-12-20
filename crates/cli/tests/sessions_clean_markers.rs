use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::Connection;
use serde_json::json;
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

async fn session(profile: &Path) {
    let id: SessionId = "markers-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id, false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "hello".into(),
            },
            Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: "call-1".into(),
                    name: "memory".into(),
                    arguments: json!({"operations": []}),
                }],
                content: Some("[memory]".into()),
                reasoning: Vec::new(),
            },
            Message::Assistant {
                content: "real answer".into(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
}

fn payloads(profile: &Path) -> Vec<String> {
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    let mut statement = connection
        .prepare("SELECT payload FROM messages ORDER BY sequence")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| row.unwrap())
        .collect()
}

#[tokio::test]
async fn dry_run_reports_and_apply_clears_with_a_backup() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile).await;

    let dry = cli(&state, &["sessions", "clean-markers", "--dry-run"]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let text = stdout(&dry);
    assert!(text.contains("Would clear 1 row(s)"), "{text}");
    assert!(
        payloads(&profile)
            .iter()
            .any(|payload| payload.contains("[memory]"))
    );

    let applied = cli(&state, &["sessions", "clean-markers"]);
    assert!(applied.status.success());
    let text = stdout(&applied);
    assert!(text.contains("Cleared 1 row(s)."), "{text}");
    assert!(text.contains("pre-clean-markers-backup"), "{text}");
    let payloads = payloads(&profile);
    assert!(!payloads.iter().any(|payload| payload.contains("[memory]")));
    assert!(
        payloads
            .iter()
            .any(|payload| payload.contains("real answer"))
    );
    let backups = std::fs::read_dir(&profile)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-clean-markers-backup")
        })
        .count();
    assert_eq!(backups, 1);

    let again = cli(&state, &["sessions", "clean-markers"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("No affected rows found"));
}

#[tokio::test]
async fn no_backup_and_missing_store_are_handled() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile).await;

    let applied = cli(&state, &["sessions", "clean-markers", "--no-backup"]);
    assert!(applied.status.success());
    assert!(!stdout(&applied).contains("backup:"));
    let backups = std::fs::read_dir(&profile)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-clean-markers-backup")
        })
        .count();
    assert_eq!(backups, 0);

    let empty_state = temporary.path().join("empty");
    let empty_profile = seed(&empty_state);
    let empty = cli(&empty_state, &["sessions", "clean-markers"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No affected rows found"));
    assert!(!empty_profile.join("sessions.sqlite3").exists());
}
