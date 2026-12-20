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

async fn session(profile: &Path, id: &str) {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id, false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "optimize me".into(),
        }])
        .await
        .unwrap();
}

#[tokio::test]
async fn optimize_keeps_the_store_readable() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "opt-1").await;

    let optimized = cli(&state, &["sessions", "optimize"]);
    assert!(
        optimized.status.success(),
        "{}",
        String::from_utf8_lossy(&optimized.stderr)
    );
    assert!(stdout(&optimized).contains("Session store optimized."));
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(listed.contains("opt-1"), "{listed}");
}

#[test]
fn a_missing_store_is_a_no_op_without_creating_it() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let optimized = cli(&state, &["sessions", "optimize"]);
    assert!(optimized.status.success());
    assert!(!profile.join("sessions.sqlite3").exists());
}
