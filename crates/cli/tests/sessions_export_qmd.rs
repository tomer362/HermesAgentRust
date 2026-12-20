#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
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
    let id: SessionId = "qmd-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "please use sk-or-v1-abcdefghijklmnop".to_owned(),
            },
            Message::Assistant {
                content: "done".to_owned(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    drop(session);
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET title = 'Demo session', source = 'cli', model = 'gpt-5', \
             billing_provider = 'openrouter', cwd = '/repo/demo', started_at = 100.0, ended_at = 200.0 \
             WHERE session_id = ?1",
            params![id.as_str()],
        )
        .unwrap();
    id
}

#[tokio::test]
async fn qmd_export_writes_frontmatter_and_a_verifiable_digest() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile).await;
    let out_dir = temporary.path().join("out dir");

    let output = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "qmd",
            "--redact",
            out_dir.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output_path = out_dir.join("qmd-1-demo-session.qmd");
    assert!(
        stdout(&output).contains(&format!("to {}", output_path.display())),
        "{}",
        stdout(&output)
    );
    assert!(out_dir.join("manifest.jsonl").is_file());
    let text = std::fs::read_to_string(&output_path).unwrap();
    assert!(text.starts_with("---\n"), "{text}");
    assert!(text.contains("session_id: \"qmd-1\""), "{text}");
    assert!(text.contains("title: \"Demo session\""), "{text}");
    assert!(text.contains("source: \"cli\""), "{text}");
    assert!(text.contains("model: \"gpt-5\""), "{text}");
    assert!(text.contains("provider: \"openrouter\""), "{text}");
    assert!(text.contains("cwd: \"/repo/demo\""), "{text}");
    assert!(text.contains("format: \"qmd\""), "{text}");
    assert!(text.contains("# Demo session"), "{text}");
    assert!(text.contains("## Messages"), "{text}");
    assert!(text.contains("### User"), "{text}");
    assert!(!text.contains("sk-or-v1-abcdefghijklmnop"), "{text}");

    let sha_line = text
        .lines()
        .find(|line| line.starts_with("- SHA256 of exported body: `"))
        .unwrap();
    let expected = sha_line
        .rsplit_once('`')
        .unwrap()
        .0
        .rsplit_once('`')
        .unwrap()
        .1
        .to_owned();
    let pending = text.replace(&expected, "pending");
    let digest = Sha256::digest(pending.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(expected, hex, "{text}");

    let unsupported = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "qmd",
            "--only",
            "user-prompts",
        ],
    );
    assert!(!unsupported.status.success());
    assert!(
        stdout(&unsupported).contains("--only user-prompts supports --format jsonl or md."),
        "{}",
        stdout(&unsupported)
    );
    // Overwrite refusal without --force.
    let again = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "qmd",
            out_dir.to_str().unwrap(),
        ],
    );
    assert!(!again.status.success());
    assert!(
        stdout(&again).contains("Export already exists"),
        "{}",
        stdout(&again)
    );
}

#[tokio::test]
async fn redact_masks_the_title_and_metadata() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile).await;
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET title = 'leak sk-or-v1-abcdefghijklmnop', cwd = '/repo/sk-or-v1-abcdefghijklmnop' \
             WHERE session_id = ?1",
            params![id.as_str()],
        )
        .unwrap();

    let output = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "qmd",
            "--redact",
            temporary.path().join("r").to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let file = std::fs::read_dir(temporary.path().join("r"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "qmd"))
        .unwrap();
    let text = std::fs::read_to_string(file).unwrap();
    assert!(!text.contains("sk-or-v1-abcdefghijklmnop"), "{text}");
    assert!(text.contains("# leak "), "{text}");
}

#[tokio::test]
async fn updated_at_uses_the_last_message_time() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id = seed_session(&profile).await;
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE messages SET timestamp = 300 WHERE session_id = ?1",
            params![id.as_str()],
        )
        .unwrap();
    drop(connection);
    let out_dir = temporary.path().join("u");
    let output = cli(
        &state,
        &[
            "sessions",
            "export",
            "--session-id",
            id.as_str(),
            "--format",
            "qmd",
            out_dir.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::fs::read_to_string(out_dir.join("qmd-1-demo-session.qmd")).unwrap();
    assert!(
        text.contains("updated_at: \"1970-01-01T00:05:00Z\""),
        "{text}"
    );
}
