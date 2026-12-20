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

async fn seed_session(profile: &Path) -> SessionId {
    let id: SessionId = "trace-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "please run echo sk-or-v1-abcdefghijklmnop".to_owned(),
            },
            Message::AssistantToolCalls {
                calls: vec![ToolCall {
                    id: "call-1".to_owned(),
                    name: "terminal".to_owned(),
                    arguments: json!({"command": "echo sk-or-v1-abcdefghijklmnop"}),
                }],
                content: Some("running".to_owned()),
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "call-1".to_owned(),
                content: "done sk-or-v1-abcdefghijklmnop".to_owned(),
                effect_disposition: None,
            },
            Message::Assistant {
                content: "finished".to_owned(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    drop(session);
    id
}

#[tokio::test]
async fn trace_export_emits_claude_code_jsonl_with_redaction() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile).await;

    let output = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "trace",
            "-",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(!text.contains("sk-or-v1-abcdefghijklmnop"), "{text}");
    let lines = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 4, "{text}");
    assert_eq!(lines[0]["type"], "user");
    assert_eq!(lines[1]["type"], "assistant");
    assert_eq!(lines[2]["type"], "user");
    assert_eq!(lines[3]["type"], "assistant");
    assert_eq!(lines[0]["parentUuid"], Value::Null);
    for pair in lines.windows(2) {
        assert_eq!(pair[1]["parentUuid"], pair[0]["uuid"]);
    }
    assert_eq!(lines[0]["sessionId"], id.as_str());
    assert_eq!(lines[0]["message"]["role"], "user");

    let blocks = lines[1]["message"]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "running");
    assert_eq!(blocks[1]["type"], "tool_use");
    assert_eq!(blocks[1]["id"], "call-1");
    assert_eq!(blocks[1]["name"], "terminal");
    let command = blocks[1]["input"]["command"].as_str().unwrap();
    assert!(command.contains("redacted"), "{command}");
    assert!(!command.contains("sk-or-v1"), "{command}");

    let result = &lines[2]["message"]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "call-1");
    assert!(!result["content"].as_str().unwrap().contains("sk-or-v1"));

    let unsupported = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "trace",
            "--only",
            "user-prompts",
            "-",
        ],
    );
    assert!(!unsupported.status.success());
    assert!(
        stdout(&unsupported).contains("--only user-prompts supports --format jsonl or md."),
        "{}",
        stdout(&unsupported)
    );
}

#[tokio::test]
async fn trace_uses_session_model_and_git_branch() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile).await;
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET model = 'gpt-5', git_branch = 'feature/x', cwd = '/work' WHERE session_id = ?1",
            rusqlite::params![id.as_str()],
        )
        .unwrap();
    drop(connection);
    let output = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "trace",
            "-",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines[1]["message"]["model"], "gpt-5");
    assert_eq!(lines[0]["gitBranch"], "feature/x");
    assert_eq!(lines[0]["cwd"], "/work");
}
