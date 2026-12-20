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
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

async fn healthy_store(profile: &Path) -> PathBuf {
    let id: SessionId = "recover-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id, false)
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
    let database = profile.join("sessions.sqlite3");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS permanent_approvals (
                 tool TEXT NOT NULL, rule TEXT NOT NULL, PRIMARY KEY (tool, rule)
             );
             INSERT INTO permanent_approvals(tool, rule) VALUES('terminal', 'git push');
             CREATE TABLE IF NOT EXISTS cron_outcomes (
                 job_id TEXT NOT NULL, occurrence TEXT NOT NULL, outcome TEXT NOT NULL
             );
             INSERT INTO cron_outcomes(job_id, occurrence, outcome) VALUES('job-1', 'occ-1', 'succeeded');
             CREATE TABLE IF NOT EXISTS delivery_ledger (
                 id TEXT PRIMARY KEY NOT NULL, target TEXT NOT NULL, job_id TEXT, state TEXT NOT NULL,
                 attempts INTEGER NOT NULL DEFAULT 0, created_at REAL NOT NULL, updated_at REAL NOT NULL,
                 last_error TEXT, next_attempt_at REAL
             );
             INSERT INTO delivery_ledger(id, target, state, created_at, updated_at)
                 VALUES('delivery-1', 'telegram', 'delivered', 1.0, 2.0);
             CREATE TABLE IF NOT EXISTS run_idempotency (
                 scope TEXT NOT NULL, idempotency_key TEXT NOT NULL, fingerprint TEXT NOT NULL,
                 run_id TEXT NOT NULL, status_json TEXT NOT NULL, owner_pid INTEGER NOT NULL DEFAULT 0,
                 owner_started TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL, updated_at REAL NOT NULL,
                 PRIMARY KEY (scope, idempotency_key)
             );
             INSERT INTO run_idempotency(scope, idempotency_key, fingerprint, run_id, status_json, created_at, updated_at)
                 VALUES('scope', 'key', 'fp', 'run-1', '{}', 1.0, 2.0);",
        )
        .unwrap();
    database
}

#[tokio::test]
async fn inspect_reports_readable_canonical_tables() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let source = healthy_store(&profile).await;

    let output = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--inspect-only",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(report["operation"], "inspect");
    assert_eq!(report["source"], source.display().to_string());
    assert_eq!(report["recoverable"], true);
    assert_eq!(report["error"], Value::Null);
    assert_eq!(report["tables"]["messages"], 2);
    assert_eq!(report["tables"]["session_metadata"], 1);

    let report_path = temporary.path().join("recovery.json");
    let with_report = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--inspect-only",
            "--report",
            report_path.to_str().unwrap(),
        ],
    );
    assert!(with_report.status.success());
    assert!(
        stdout(&with_report).contains("Recovery report:"),
        "{}",
        stdout(&with_report)
    );
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(written["recoverable"], true);

    let overwrite = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--inspect-only",
            "--report",
            report_path.to_str().unwrap(),
        ],
    );
    assert_eq!(overwrite.status.code(), Some(2));
    assert!(
        stdout(&overwrite).contains("refusing to overwrite existing report"),
        "{}",
        stdout(&overwrite)
    );

    let output_db = temporary.path().join("recovered.db");
    let rebuilt = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--output",
            output_db.to_str().unwrap(),
        ],
    );
    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    assert!(
        stdout(&rebuilt).contains("Recovering canonical session data into a new database"),
        "{}",
        stdout(&rebuilt)
    );
    let rebuilt_text = stdout(&rebuilt);
    let payload: Value =
        serde_json::from_str(&rebuilt_text[rebuilt_text.find('{').unwrap()..]).unwrap();
    assert_eq!(payload["operation"], "recover");
    assert_eq!(payload["output"], output_db.display().to_string());
    assert_eq!(payload["tables"]["messages"], 2);
    assert_eq!(payload["tables"]["session_metadata"], 1);
    let recovered = rusqlite::Connection::open(&output_db).unwrap();
    let messages: i64 = recovered
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(messages, 2);
    assert_eq!(payload["tables"]["permanent_approvals"], 1);
    assert_eq!(payload["tables"]["cron_outcomes"], 1);
    assert_eq!(payload["tables"]["delivery_ledger"], 1);
    assert_eq!(payload["tables"]["run_idempotency"], 1);
    let approvals: i64 = recovered
        .query_row("SELECT COUNT(*) FROM permanent_approvals", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(approvals, 1);
    let outcomes: i64 = recovered
        .query_row("SELECT COUNT(*) FROM cron_outcomes", [], |row| row.get(0))
        .unwrap();
    assert_eq!(outcomes, 1);
    let deliveries: i64 = recovered
        .query_row("SELECT COUNT(*) FROM delivery_ledger", [], |row| row.get(0))
        .unwrap();
    assert_eq!(deliveries, 1);
    let reservations: i64 = recovered
        .query_row("SELECT COUNT(*) FROM run_idempotency", [], |row| row.get(0))
        .unwrap();
    assert_eq!(reservations, 1);
    drop(recovered);

    let existing = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--output",
            output_db.to_str().unwrap(),
        ],
    );
    assert_eq!(existing.status.code(), Some(2));
    assert!(
        stdout(&existing).contains("refusing to overwrite existing database"),
        "{}",
        stdout(&existing)
    );
}

#[test]
fn corrupt_sources_and_unported_rebuilds_fail() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let corrupt = temporary.path().join("corrupt.db");
    std::fs::write(&corrupt, b"not a sqlite database").unwrap();

    let output = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            corrupt.to_str().unwrap(),
            "--inspect-only",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(report["recoverable"], false);
    assert!(report["error"].as_str().is_some(), "{report}");

    let rebuild = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            corrupt.to_str().unwrap(),
            "--output",
            temporary.path().join("out.db").to_str().unwrap(),
        ],
    );
    assert_eq!(rebuild.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&rebuild.stderr).contains("rebuild session database"),
        "{}",
        String::from_utf8_lossy(&rebuild.stderr)
    );
}

#[test]
fn incompatible_flags_are_refused() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let source = temporary.path().join("source.db");
    std::fs::write(&source, b"x").unwrap();

    let with_output = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--inspect-only",
            "--output",
            temporary.path().join("out.db").to_str().unwrap(),
        ],
    );
    assert_eq!(with_output.status.code(), Some(2));
    assert!(
        stdout(&with_output).contains("--output cannot be used with --inspect-only"),
        "{}",
        stdout(&with_output)
    );

    let partial = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--inspect-only",
            "--allow-partial",
        ],
    );
    assert_eq!(partial.status.code(), Some(2));
    assert!(
        stdout(&partial).contains("--allow-partial cannot be used with --inspect-only"),
        "{}",
        stdout(&partial)
    );

    let missing_output = cli(
        &state,
        &["sessions", "recover", "--source", source.to_str().unwrap()],
    );
    assert_eq!(missing_output.status.code(), Some(2));
    assert!(
        stdout(&missing_output).contains("--output is required unless --inspect-only"),
        "{}",
        stdout(&missing_output)
    );

    let salvage = cli(
        &state,
        &[
            "sessions",
            "recover",
            "--source",
            source.to_str().unwrap(),
            "--output",
            temporary.path().join("out.db").to_str().unwrap(),
            "--allow-partial",
        ],
    );
    assert_eq!(salvage.status.code(), Some(1));
    assert!(
        stdout(&salvage).contains("salvage (--allow-partial) is not ported"),
        "{}",
        stdout(&salvage)
    );
}
