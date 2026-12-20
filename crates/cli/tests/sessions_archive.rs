use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::{Connection, params};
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

async fn session(profile: &Path, id: &str, age_days: f64) {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "archive me".into(),
        }])
        .await
        .unwrap();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - age_days * 86400.0;
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE messages SET timestamp = ?1 WHERE session_id = ?2",
            params![stamp, id.as_str()],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET started_at = ?1, ended_at = ?1 WHERE session_id = ?2",
            params![stamp, id.as_str()],
        )
        .unwrap();
}

fn archived(profile: &Path, id: &str) -> bool {
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .query_row(
            "SELECT archived FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
        != 0
}

#[tokio::test]
async fn archive_spares_pinned_and_sets_the_flag() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "old-unpinned", 40.0).await;
    session(&profile, "old-pinned", 40.0).await;
    session(&profile, "recent", 0.0).await;
    let pinned = cli(&state, &["sessions", "pin", "old-pinned"]);
    assert!(pinned.status.success());

    let dry = cli(
        &state,
        &["sessions", "archive", "--older-than", "30d", "--dry-run"],
    );
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let text = stdout(&dry);
    assert!(text.contains("old-unpinned"), "{text}");
    assert!(!text.contains("  old-pinned"), "{text}");
    assert!(text.contains("Dry run"), "{text}");
    assert!(!archived(&profile, "old-unpinned"));

    let archived_run = cli(
        &state,
        &["sessions", "archive", "--older-than", "30d", "--yes"],
    );
    assert!(archived_run.status.success());
    assert!(stdout(&archived_run).contains("Archived 1 session(s)."));
    assert!(archived(&profile, "old-unpinned"));
    assert!(!archived(&profile, "old-pinned"));
    assert!(!archived(&profile, "recent"));
}

#[test]
fn invalid_age_is_rejected() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(
        &state,
        &["sessions", "archive", "--older-than", "soon", "--yes"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Invalid value for --older-than"));
}

fn set_source_title(profile: &Path, id: &str, source: &str, title: &str) {
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET source = ?1, title = ?2 WHERE session_id = ?3",
            params![source, title, id],
        )
        .unwrap();
}

#[tokio::test]
async fn archive_filters_by_source_and_title() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "telegram-old", 40.0).await;
    session(&profile, "cli-old", 40.0).await;
    session(&profile, "report-old", 40.0).await;
    set_source_title(&profile, "telegram-old", "telegram", "Chat");
    set_source_title(&profile, "cli-old", "cli", "Chat");
    set_source_title(&profile, "report-old", "cli", "Weekly report");

    let by_source = stdout(&cli(
        &state,
        &[
            "sessions",
            "archive",
            "--older-than",
            "30d",
            "--source",
            "telegram",
            "--dry-run",
        ],
    ));
    assert!(by_source.contains("telegram-old"), "{by_source}");
    assert!(!by_source.contains("cli-old"), "{by_source}");
    assert!(!by_source.contains("report-old"), "{by_source}");

    let by_title = stdout(&cli(
        &state,
        &[
            "sessions",
            "archive",
            "--older-than",
            "30d",
            "--title",
            "weekly",
            "--dry-run",
        ],
    ));
    assert!(by_title.contains("report-old"), "{by_title}");
    assert!(!by_title.contains("telegram-old"), "{by_title}");

    let combined = stdout(&cli(
        &state,
        &[
            "sessions",
            "archive",
            "--older-than",
            "30d",
            "--source",
            "cli",
            "--title",
            "chat",
            "--dry-run",
        ],
    ));
    assert!(combined.contains("cli-old"), "{combined}");
    assert!(!combined.contains("report-old"), "{combined}");
    assert!(!combined.contains("telegram-old"), "{combined}");
}
