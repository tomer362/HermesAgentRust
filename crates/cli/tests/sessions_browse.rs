#![forbid(unsafe_code)]

//! Scripted-stdin tests for the line-oriented `hermes browse` / `hermes sessions` picker.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rusqlite::{Connection, params};
use tempfile::TempDir;

fn hermes(state: &Path, args: &[&str], input: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn seed(state: &Path) {
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(state.join("config.yaml"), "{}\n").unwrap();
    let connection = Connection::open(state.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL, timestamp REAL
             );
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL,
                ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0,
                tool_call_count INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
    for (id, source, title, timestamp, count) in [
        ("alpha-session", "cli", "Alpha project", 100.0, 3),
        ("beta-session", "telegram", "Beta project", 200.0, 5),
    ] {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES(?1,?2,?3,?4,?5)",
                params![id, source, title, timestamp, count],
            )
            .unwrap();
        for sequence in 1..=count {
            connection
                .execute(
                    "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','hello',?2,?3)",
                    params![id, sequence, timestamp],
                )
                .unwrap();
        }
    }
}

#[test]
fn browse_selects_retries_invalid_and_filters_sessions() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);

    let selected = hermes(&state, &["browse"], "wat\n9\n2\n");
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let text = stdout(&selected);
    assert!(text.contains("Browse sessions"), "{text}");
    assert!(text.contains("Beta project"), "{text}");
    assert!(
        text.contains("Invalid input. Enter a number or q to cancel."),
        "{text}"
    );
    assert!(
        text.contains("Invalid selection. Enter 1-2 or q to cancel."),
        "{text}"
    );
    assert!(text.contains("Resuming session: alpha-session"), "{text}");
    assert!(
        text.contains("Run: hermes chat --resume alpha-session"),
        "{text}"
    );

    let filtered = hermes(&state, &["sessions", "browse"], "/beta\n1\n");
    assert!(filtered.status.success());
    let text = stdout(&filtered);
    assert!(text.contains("Resuming session: beta-session"), "{text}");
    // The initial unfiltered listing still shows Alpha once; the filtered listing only shows Beta.
    assert_eq!(text.matches("Alpha project").count(), 1, "{text}");

    let cancelled = hermes(&state, &["browse"], "q\n");
    assert!(cancelled.status.success());
    assert!(stdout(&cancelled).contains("Cancelled."));

    let eof = hermes(&state, &["browse"], "");
    assert!(eof.status.success());
    assert!(stdout(&eof).contains("Cancelled."));
}

#[test]
fn bare_sessions_lists_when_stdin_is_not_a_terminal() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = hermes(&state, &["sessions"], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Beta project"), "{text}");
    assert!(text.contains("Alpha project"), "{text}");
    assert!(!text.contains("Browse sessions"), "{text}");
}

#[test]
fn browse_reports_empty_store() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "{}\n").unwrap();
    let output = hermes(&state, &["browse"], "");
    assert!(output.status.success());
    assert!(stdout(&output).contains("No sessions found."));
}
