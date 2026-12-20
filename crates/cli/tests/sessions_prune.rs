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
            content: "prune me".into(),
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

#[tokio::test]
async fn prune_spares_pinned_and_keeps_recent_sessions() {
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
        &["sessions", "prune", "--older-than", "30d", "--dry-run"],
    );
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let text = stdout(&dry);
    assert!(text.contains("old-unpinned"), "{text}");
    assert!(!text.contains("  old-pinned"), "{text}");
    assert!(
        text.contains("1 pinned session also match these filters but will NOT be deleted"),
        "{text}"
    );
    assert!(text.contains("Dry run"), "{text}");

    let pruned = cli(
        &state,
        &["sessions", "prune", "--older-than", "30d", "--yes"],
    );
    assert!(pruned.status.success());
    assert!(stdout(&pruned).contains("Pruned 1 session(s)."));
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("old-unpinned"), "{listed}");
    assert!(listed.contains("old-pinned"), "{listed}");
    assert!(listed.contains("recent"), "{listed}");

    let all = cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--yes",
            "--include-pinned",
        ],
    );
    assert!(all.status.success());
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("old-pinned"), "{listed}");
    assert!(listed.contains("recent"), "{listed}");
}

#[test]
fn invalid_age_is_rejected() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(
        &state,
        &["sessions", "prune", "--older-than", "soon", "--yes"],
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
async fn prune_filters_by_source_and_title() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "telegram-old", 40.0).await;
    session(&profile, "cli-old", 40.0).await;
    session(&profile, "report-old", 40.0).await;
    set_source_title(&profile, "telegram-old", "telegram", "Chat");
    set_source_title(&profile, "cli-old", "cli", "Chat");
    set_source_title(&profile, "report-old", "cli", "Weekly report");

    let dry = stdout(&cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--title",
            "weekly",
            "--dry-run",
        ],
    ));
    assert!(dry.contains("report-old"), "{dry}");
    assert!(!dry.contains("cli-old"), "{dry}");
    assert!(!dry.contains("telegram-old"), "{dry}");

    let pruned = cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--source",
            "telegram",
            "--yes",
        ],
    );
    assert!(pruned.status.success());
    assert!(stdout(&pruned).contains("Pruned 1 session(s)."));

    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("telegram-old"), "{listed}");
    assert!(listed.contains("cli-old"), "{listed}");
    assert!(listed.contains("report-old"), "{listed}");
}

#[tokio::test]
async fn archived_sessions_are_excluded_unless_requested() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "archived-old", 40.0).await;

    let archived = cli(
        &state,
        &["sessions", "archive", "--older-than", "30d", "--yes"],
    );
    assert!(archived.status.success());

    let default = cli(
        &state,
        &["sessions", "prune", "--older-than", "30d", "--yes"],
    );
    assert!(default.status.success());
    assert!(stdout(&default).contains("No sessions match (last active before"));
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("archived-old"), "{listed}");

    let included = cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--include-archived",
            "--yes",
        ],
    );
    assert!(included.status.success());
    assert!(stdout(&included).contains("Pruned 1 session(s)."));
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("archived-old"), "{listed}");
}

async fn empty_session(profile: &Path, id: &str, age_days: f64) {
    let id: SessionId = id.parse().unwrap();
    SqliteSession::open(profile.to_owned(), id.clone(), false)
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
            "INSERT OR REPLACE INTO session_metadata(session_id, source, started_at, ended_at, message_count) \
             VALUES(?1, 'cli', ?2, ?2, 0)",
            params![id.as_str(), stamp],
        )
        .unwrap();
}

#[tokio::test]
async fn never_active_prunes_only_unused_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    empty_session(&profile, "never-used", 40.0).await;
    session(&profile, "used-old", 40.0).await;

    let dry = cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--never-active",
            "--dry-run",
        ],
    );
    assert!(dry.status.success());
    let text = stdout(&dry);
    assert!(text.contains("never-used"), "{text}");
    assert!(!text.contains("used-old"), "{text}");

    let pruned = cli(
        &state,
        &[
            "sessions",
            "prune",
            "--older-than",
            "30d",
            "--never-active",
            "--yes",
        ],
    );
    assert!(pruned.status.success());
    assert!(stdout(&pruned).contains("Deleted 1 never-active session(s)"));

    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("never-used"), "{listed}");
    assert!(listed.contains("used-old"), "{listed}");
}

#[test]
fn prune_scans_more_than_two_hundred_candidates() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT, sequence INTEGER NOT NULL, timestamp REAL
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL,
            message_count INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0,
            archived INTEGER NOT NULL DEFAULT 0, auto_archived INTEGER NOT NULL DEFAULT 0
         );",
        )
        .unwrap();
    let old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - 5.0 * 86400.0;
    for index in 0..250 {
        let id = format!("bulk-{index:03}");
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES(?1,'cli',?2,?3,1)",
                params![id, format!("Bulk {index}"), old],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','hello',1,?2)",
                params![id, old],
            )
            .unwrap();
    }
    drop(connection);

    let output = cli(
        &state,
        &["sessions", "prune", "--older-than", "1", "--dry-run"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("250 session(s) match ("),
        "{}",
        stdout(&output)
    );
}

#[test]
fn prunes_more_than_two_hundred_candidates() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL, timestamp REAL
            );
            CREATE TABLE IF NOT EXISTS session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL,
                ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0,
                auto_archived INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
    let old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        - 2.0 * 86400.0;
    for index in 0..205 {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES(?1,'cli',?2,?3,0)",
                params![format!("bulk-{index:03}"), format!("Bulk {index}"), old],
            )
            .unwrap();
    }
    drop(connection);

    let output = cli(
        &state,
        &["sessions", "prune", "--older-than", "1", "--dry-run"],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("205 session(s) match ("),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn prune_defaults_to_ninety_days() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session(&profile, "default-age", 100.0).await;
    let output = cli(&state, &["sessions", "prune", "--dry-run"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("1 session(s) match (last active before"),
        "{}",
        stdout(&output)
    );
}
