#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use serde_json::{Value, json};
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

async fn append_call(session: &mut SqliteSession, call_id: &str, command: &str, result: &str) {
    session
        .append(&[
            Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: call_id.to_owned(),
                    name: "terminal".to_owned(),
                    arguments: json!({"command": command}),
                }],
                content: None,
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: call_id.to_owned(),
                content: result.to_owned(),
                effect_disposition: None,
            },
        ])
        .await
        .unwrap();
}

async fn open_session(profile: &Path, id: &str) -> SqliteSession {
    let id: SessionId = id.parse().unwrap();
    SqliteSession::open(profile.to_path_buf(), id, false)
        .await
        .unwrap()
}

#[tokio::test]
async fn ranks_approved_dangerous_commands_and_excludes_blocked_or_unsafe_ones() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut session = open_session(&profile, "approvals-1").await;
    append_call(&mut session, "1", "git push --force origin main", "ok").await;
    append_call(&mut session, "2", "git push --force origin main", "ok").await;
    append_call(
        &mut session,
        "3",
        "git push --force origin dev",
        "BLOCKED: User denied",
    )
    .await;
    append_call(&mut session, "4", "systemctl restart nginx", "ok").await;
    append_call(&mut session, "5", "rm -rf build", "ok").await;
    append_call(&mut session, "6", "rm -rf /", "ok").await;
    drop(session);

    let report = cli(&state, &["approvals", "suggest", "--json"]);
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&report).trim()).unwrap();
    assert_eq!(payload["days"], 90);
    let proposals = payload["proposals"].as_array().unwrap();
    assert_eq!(proposals.len(), 1, "{payload}");
    assert_eq!(proposals[0]["n"], 1);
    assert_eq!(proposals[0]["pattern"], "git push *");
    assert_eq!(proposals[0]["kind"], "glob");
    assert_eq!(proposals[0]["count"], 2);
    assert_eq!(
        proposals[0]["examples"],
        json!(["git push --force origin main"])
    );

    let applied = cli(&state, &["approvals", "suggest", "--apply", "1", "--json"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&applied).trim()).unwrap();
    assert_eq!(payload["applied"], json!(["git push *"]));
    assert_eq!(payload["allowlist_size"], 1);
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("command_allowlist:"), "{config}");
    assert!(config.contains("git push *"), "{config}");

    let again = cli(&state, &["approvals", "suggest", "--json"]);
    let payload: Value = serde_json::from_str(stdout(&again).trim()).unwrap();
    assert_eq!(payload["proposals"], json!([]), "{payload}");
}

#[tokio::test]
async fn text_report_and_invalid_apply_are_handled() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut session = open_session(&profile, "approvals-2").await;
    append_call(&mut session, "1", "git push --force origin main", "ok").await;
    append_call(&mut session, "2", "git push --force origin main", "ok").await;
    drop(session);

    let text = stdout(&cli(&state, &["approvals", "suggest"]));
    assert!(
        text.contains("Proposed command_allowlist additions"),
        "{text}"
    );
    assert!(
        text.contains("1. git push *    \u{2014} approved 2x"),
        "{text}"
    );
    assert!(text.contains("e.g. git push --force origin main"), "{text}");

    let invalid = cli(&state, &["approvals", "suggest", "--apply", "9"]);
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        stdout(&invalid).contains("--apply error: selection 9 out of range"),
        "{}",
        stdout(&invalid)
    );

    let empty_state = temporary.path().join("empty-home");
    seed(&empty_state);
    let missing = cli(&empty_state, &["approvals", "suggest", "--json"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stdout(&missing).contains("Session database not found"),
        "{}",
        stdout(&missing)
    );
}

#[tokio::test]
async fn alternate_database_path_is_scanned() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut session = open_session(&profile, "approvals-3").await;
    append_call(&mut session, "1", "git push --force origin main", "ok").await;
    append_call(&mut session, "2", "git push --force origin main", "ok").await;
    drop(session);

    let alternate = temporary.path().join("alternate.db");
    std::fs::copy(profile.join("sessions.sqlite3"), &alternate).unwrap();
    let report = cli(
        &state,
        &[
            "approvals",
            "suggest",
            "--db",
            alternate.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&report).trim()).unwrap();
    assert_eq!(payload["db"], alternate.display().to_string());
    assert_eq!(payload["proposals"][0]["pattern"], "git push *");
}
