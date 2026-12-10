#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use serde_json::Value;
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

async fn session_with_prompt(profile: &Path, id: &str, prompt: &str) -> SessionId {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "hello".to_owned(),
        }])
        .await
        .unwrap();
    hermes_sqlite::pin_system_prompt(profile.to_path_buf(), id.clone(), prompt.to_owned())
        .await
        .unwrap();
    drop(session);
    id
}

#[tokio::test]
async fn refreshes_every_stored_prompt_and_reports_json() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let first = session_with_prompt(&profile, "prompt-1", "old prompt one").await;
    let second = session_with_prompt(&profile, "prompt-2", "old prompt two").await;

    let output = cli(&state, &["sessions", "refresh-prompts", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["sessions"], 2);
    assert_eq!(payload["session_id"], Value::Null);
    assert!(payload["epoch"].as_i64().unwrap() > 0);
    for id in [&first, &second] {
        assert!(
            hermes_sqlite::stored_system_prompt(profile.clone(), id.clone())
                .await
                .unwrap()
                .is_none()
        );
    }

    let again = cli(&state, &["sessions", "refresh-prompts", "--json"]);
    let payload: Value = serde_json::from_str(stdout(&again).trim()).unwrap();
    assert_eq!(payload["sessions"], 0);
}

#[tokio::test]
async fn one_session_refresh_and_text_scope() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let target = session_with_prompt(&profile, "prompt-1", "target prompt").await;
    let kept = session_with_prompt(&profile, "prompt-2", "kept prompt").await;

    let output = cli(
        &state,
        &[
            "sessions",
            "refresh-prompts",
            "--session",
            target.as_str(),
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["sessions"], 1);
    assert_eq!(payload["session_id"], target.as_str());
    assert!(
        hermes_sqlite::stored_system_prompt(profile.clone(), target.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        hermes_sqlite::stored_system_prompt(profile.clone(), kept.clone())
            .await
            .unwrap()
            .is_some()
    );

    let text = stdout(&cli(
        &state,
        &["sessions", "refresh-prompts", "--session", kept.as_str()],
    ));
    assert!(
        text.contains(&format!(
            "Requested a system prompt refresh for {} (1 session(s) with a stored prompt).",
            kept.as_str()
        )),
        "{text}"
    );
    assert!(
        text.contains("Each rebuilds its prompt from the current SOUL.md"),
        "{text}"
    );

    let missing = cli(
        &state,
        &["sessions", "refresh-prompts", "--session", "nope", "--json"],
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stdout(&missing).contains("No session matches 'nope'."),
        "{}",
        stdout(&missing)
    );
}
