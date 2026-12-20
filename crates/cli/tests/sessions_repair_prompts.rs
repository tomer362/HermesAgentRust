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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

async fn seed_session(profile: &Path, prompt: Option<&str>) -> SessionId {
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "hello".to_owned(),
            },
            Message::Assistant {
                content: "hi".to_owned(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    if let Some(prompt) = prompt {
        hermes_sqlite::pin_system_prompt(profile.to_path_buf(), id.clone(), prompt.to_owned())
            .await
            .unwrap();
    }
    id
}

#[tokio::test]
async fn targeted_clear_removes_a_stored_prompt() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile, Some("a healthy prompt")).await;

    let output = cli(
        &state,
        &[
            "sessions",
            "repair-prompts",
            id.as_str(),
            "--apply",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["findings"][0]["id"], id.as_str());
    assert_eq!(payload["findings"][0]["reason"], "targeted clear");
    assert_eq!(payload["cleared"], serde_json::json!([id.as_str()]));
    assert!(
        hermes_sqlite::stored_system_prompt(profile.clone(), id.clone())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn targeted_session_without_a_prompt_reports_nothing_to_clear() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile, None).await;

    let output = cli(&state, &["sessions", "repair-prompts", id.as_str()]);
    assert!(output.status.success());
    assert!(
        stdout(&output).contains("already has no stored prompt; nothing to clear."),
        "{}",
        stdout(&output)
    );
}

#[test]
fn unknown_targets_exit_non_zero() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["sessions", "repair-prompts", "nope", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout(&output).contains("No session matches \"nope\"."),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn scan_reports_prompt_rows_without_pin_evidence_as_unverifiable() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let healthy = seed_session(
        &profile,
        Some(&format!(
            "prefix\n{}",
            hermes_tools::dispatcher::SKILLS_GUIDANCE
        )),
    )
    .await;
    let degraded = seed_session(&profile, Some("a reduced-toolset prompt")).await;

    let report = cli(&state, &["sessions", "repair-prompts", "--json"]);
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&report).trim()).unwrap();
    assert_eq!(payload["findings"], serde_json::json!([]));
    assert_eq!(payload["cleared"], serde_json::json!([]));
    let unverifiable = payload["unverifiable"].as_array().unwrap();
    assert_eq!(unverifiable.len(), 1, "{payload}");
    assert_eq!(unverifiable[0]["id"], degraded.as_str());
    assert!(
        unverifiable[0]["reason"]
            .as_str()
            .unwrap()
            .contains("tools[] pin")
    );
    assert!(
        !unverifiable
            .iter()
            .any(|row| row["id"].as_str() == Some(healthy.as_str())),
        "{payload}"
    );

    let applied = cli(&state, &["sessions", "repair-prompts", "--apply", "--json"]);
    assert!(applied.status.success());
    let payload: Value = serde_json::from_str(stdout(&applied).trim()).unwrap();
    assert_eq!(payload["cleared"], serde_json::json!([]));
    assert!(
        hermes_sqlite::stored_system_prompt(profile.clone(), degraded.clone())
            .await
            .unwrap()
            .is_some()
    );
}
