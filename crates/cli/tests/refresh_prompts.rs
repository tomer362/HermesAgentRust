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
async fn refresh_records_an_epoch_and_keeps_stored_prompts() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let first = session_with_prompt(&profile, "prompt-1", "old prompt one").await;
    let second = session_with_prompt(&profile, "prompt-2", "old prompt two").await;

    let output = cli(&state, &["sessions", "refresh-prompts", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("\"epoch\": 1, \"session_id\": null, \"sessions\": 2"),
        "{text}"
    );
    for id in [&first, &second] {
        assert!(
            hermes_sqlite::stored_system_prompt(profile.clone(), id.clone())
                .await
                .unwrap()
                .is_some()
        );
    }
    let again = cli(&state, &["sessions", "refresh-prompts", "--json"]);
    let payload: Value = serde_json::from_str(stdout(&again).trim()).unwrap();
    assert_eq!(payload["epoch"], 2);
    assert_eq!(payload["sessions"], 2);
}

#[tokio::test]
async fn one_session_refresh_resolves_through_the_compression_tip() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let root = session_with_prompt(&profile, "prompt-1", "root prompt").await;
    let tip = session_with_prompt(&profile, "prompt-2", "tip prompt").await;
    {
        let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET end_reason = 'compression' WHERE session_id = ?1",
                [root.as_str()],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET parent_session_id = ?2 WHERE session_id = ?1",
                [tip.as_str(), root.as_str()],
            )
            .unwrap();
    }

    let output = cli(
        &state,
        &[
            "sessions",
            "refresh-prompts",
            "--session",
            root.as_str(),
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["session_id"], tip.as_str());
    assert_eq!(payload["sessions"], 1);
    assert_eq!(
        hermes_sqlite::prompt_refresh_epoch(&profile, tip.as_str()).unwrap(),
        1
    );
    assert_eq!(
        hermes_sqlite::prompt_refresh_epoch(&profile, root.as_str()).unwrap(),
        0
    );

    let text = stdout(&cli(
        &state,
        &["sessions", "refresh-prompts", "--session", tip.as_str()],
    ));
    assert!(
        text.contains(&format!(
            "Requested a system prompt refresh for {} (1 session(s) with a stored prompt).",
            tip.as_str()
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

#[tokio::test]
async fn a_session_rebuilds_its_prompt_once_after_a_request_and_across_restarts() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = session_with_prompt(&profile, "prompt-1", "old prompt").await;
    let resolve = || async {
        let mut tools = hermes_tools::Tools::new(false, &[], None, &profile);
        hermes_gateway::session_prompt::resolve(
            &profile,
            &id,
            &mut tools,
            Some("fresh soul persona".to_owned()),
        )
        .await
        .unwrap()
    };

    // No request: the stored prompt is replayed verbatim.
    assert_eq!(resolve().await.as_deref(), Some("old prompt"));

    let output = cli(&state, &["sessions", "refresh-prompts"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let rebuilt = resolve().await.unwrap();
    assert_ne!(rebuilt, "old prompt");
    assert!(rebuilt.contains("fresh soul persona"), "{rebuilt}");
    assert_eq!(
        hermes_sqlite::applied_prompt_epoch(&profile, id.as_str()).unwrap(),
        1
    );
    // The request is satisfied: later turns (and restarts) reuse the rebuilt bytes.
    assert_eq!(resolve().await.as_deref(), Some(rebuilt.as_str()));
}
