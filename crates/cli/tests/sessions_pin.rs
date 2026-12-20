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
            content: "pin me".into(),
        }])
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn pin_lists_json_and_unpin() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "pin-1-abc").await;

    let pinned = cli(&state, &["sessions", "pin", "pin-1"]);
    assert!(
        pinned.status.success(),
        "{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    assert!(stdout(&pinned).contains("Pinned session 'pin-1-abc'."));

    let list = cli(&state, &["sessions", "pinned"]);
    assert!(list.status.success());
    let text = stdout(&list);
    assert!(text.contains("pin-1-abc"), "{text}");

    let json = cli(&state, &["sessions", "pinned", "--json"]);
    let text = stdout(&json);
    assert!(text.contains("\"id\": \"pin-1-abc\""), "{text}");
    assert!(text.contains("\"message_count\": 1"), "{text}");

    let unpinned = cli(&state, &["sessions", "unpin", "pin-1-abc"]);
    assert!(unpinned.status.success());
    assert!(stdout(&unpinned).contains("Unpinned session 'pin-1-abc'."));
    let empty = stdout(&cli(&state, &["sessions", "pinned"]));
    assert!(empty.contains("No pinned sessions"), "{empty}");
}

#[tokio::test]
async fn pin_reports_missing_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "pin-2").await;

    let missing = cli(&state, &["sessions", "pin", "nope"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stdout).contains("No session 'nope'"));
}

#[tokio::test]
async fn pin_and_unpin_print_the_session_title() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "pin-3").await;
    let renamed = cli(&state, &["sessions", "rename", "pin-3", "Pinned", "title"]);
    assert!(renamed.status.success());
    let pinned = cli(&state, &["sessions", "pin", "pin-3"]);
    assert!(pinned.status.success());
    assert!(stdout(&pinned).contains("(Pinned title)"));
    let unpinned = cli(&state, &["sessions", "unpin", "pin-3"]);
    assert!(unpinned.status.success());
    assert!(stdout(&unpinned).contains("(Pinned title)"));
}

#[tokio::test]
async fn pin_and_unpin_accept_multiple_ids() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "multi-1").await;
    session(&profile, "multi-2").await;
    let pinned = cli(&state, &["sessions", "pin", "multi-1", "multi-2"]);
    assert!(pinned.status.success());
    let text = stdout(&pinned);
    assert!(text.contains("Pinned session 'multi-1'."), "{text}");
    assert!(text.contains("Pinned session 'multi-2'."), "{text}");
    let unpinned = cli(&state, &["sessions", "unpin", "multi-1", "multi-2"]);
    assert!(unpinned.status.success());
    let text = stdout(&unpinned);
    assert!(text.contains("Unpinned session 'multi-1'."), "{text}");
    assert!(text.contains("Unpinned session 'multi-2'."), "{text}");
}
