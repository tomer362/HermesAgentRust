use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
            content: "rename me".into(),
        }])
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn rename_sanitizes_and_rejects_duplicates() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "rename-1").await;
    session(&profile, "rename-2").await;

    let renamed = cli(
        &state,
        &["sessions", "rename", "rename-1", "My", "new", "title"],
    );
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    assert!(stdout(&renamed).contains("Session 'rename-1' renamed to: My new title"));
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(listed.contains("My new title"), "{listed}");

    let duplicate = cli(
        &state,
        &["sessions", "rename", "rename-2", "My", "new", "title"],
    );
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stdout).contains("already in use"));

    let empty = cli(&state, &["sessions", "rename", "rename-2", "   "]);
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stdout).contains("cannot be empty"));

    let missing = cli(&state, &["sessions", "rename", "nope", "Some", "title"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stdout).contains("No session 'nope'"));
}
