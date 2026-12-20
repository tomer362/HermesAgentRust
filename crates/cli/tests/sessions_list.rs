use std::process::{Command, Output};

use rusqlite::{Connection, params};
use tempfile::TempDir;

fn list(state: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(["--state-dir"])
        .arg(state)
        .args(["sessions", "list"])
        .args(args)
        .output()
        .unwrap()
}

fn list_profile(state: &std::path::Path, profile: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(["--state-dir"])
        .arg(state)
        .args(["--profile", profile, "sessions", "list"])
        .output()
        .unwrap()
}

#[test]
fn lists_recent_human_sessions_and_respects_all_source_and_limit() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT, sequence INTEGER NOT NULL, timestamp REAL
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL,
            message_count INTEGER NOT NULL DEFAULT 0, tool_call_count INTEGER NOT NULL DEFAULT 0
         );",
        )
        .unwrap();
    for (id, source, title, timestamp, count) in [
        ("human-new", "cli", "Newest", 300.0, 1),
        ("automated", "cron", "Job", 400.0, 1),
        ("empty", "telegram", "Empty", 500.0, 0),
        ("human-old", "telegram", "Older", 100.0, 1),
    ] {
        connection.execute(
            "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES(?1,?2,?3,?4,?5)",
            params![id, source, title, timestamp, count],
        ).unwrap();
        if count > 0 {
            connection.execute(
                "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','PRIVATE_TRANSCRIPT',1,?2)",
                params![id, timestamp],
            ).unwrap();
        }
    }
    drop(connection);
    let before = std::fs::read(&path).unwrap();
    let output = list(&state, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.find("human-new").unwrap() < stdout.find("human-old").unwrap());
    assert!(!stdout.contains("automated"));
    assert!(!stdout.contains("empty"));
    assert!(!stdout.contains("PRIVATE_TRANSCRIPT"));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let source = list(&state, &["--source", "telegram"]);
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
    let source = String::from_utf8(source.stdout).unwrap();
    assert!(source.contains("human-old"));
    assert!(source.contains("empty"));
    assert!(!source.contains("human-new"));

    let all = list(&state, &["--all"]);
    let all = String::from_utf8(all.stdout).unwrap();
    assert!(all.contains("human-new"));
    assert!(all.contains("automated"));
    assert!(all.contains("empty"));
}

#[test]
fn rejects_bad_limits_and_sqlite_sidecars_without_creating_database() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let invalid = list(&state, &["--limit", "201"]);
    assert!(!invalid.status.success());
    assert!(!state.join("sessions.sqlite3").exists());

    let path = state.join("sessions.sqlite3");
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, sequence INTEGER); CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY);",
    ).unwrap();
    std::fs::write(path.with_file_name("sessions.sqlite3-wal"), b"marker").unwrap();
    let output = list(&state, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("sidecar"));
}

#[test]
fn missing_database_is_empty_and_named_profile_is_scoped() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let missing = list(&state, &[]);
    assert!(missing.status.success());
    assert_eq!(
        String::from_utf8(missing.stdout).unwrap(),
        "No sessions found.\n"
    );
    assert!(!state.join("sessions.sqlite3").exists());

    let profile = state.join("profiles/work");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let db = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, sequence INTEGER); \
         CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY, source TEXT, title TEXT, \
         started_at REAL, ended_at REAL, message_count INTEGER); \
         INSERT INTO session_metadata VALUES('only-work','cli','Scoped',1,NULL,1); \
         INSERT INTO messages(session_id,role,sequence) VALUES('only-work','user',1);",
    ).unwrap();
    drop(db);
    let selected = list_profile(&state, "work");
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    assert!(
        String::from_utf8(selected.stdout)
            .unwrap()
            .contains("only-work")
    );
    let default = list(&state, &[]);
    assert!(default.status.success());
    assert!(
        !String::from_utf8(default.stdout)
            .unwrap()
            .contains("only-work")
    );
}

#[test]
fn workspace_and_title_filters_and_columns() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT, sequence INTEGER NOT NULL, timestamp REAL
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL,
            message_count INTEGER NOT NULL DEFAULT 0, cwd TEXT, git_repo_root TEXT
         );",
        )
        .unwrap();
    for (id, title, cwd, root, timestamp) in [
        (
            "repo-a",
            "Alpha report",
            "/home/u/projects/alpha",
            "/home/u/projects/alpha",
            300.0,
        ),
        (
            "repo-b",
            "Other",
            "/home/u/projects/beta",
            "/home/u/projects/beta",
            200.0,
        ),
        ("dir", "Alpha notes", "/tmp/work", "", 100.0),
    ] {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count,cwd,git_repo_root) \
                 VALUES(?1,'cli',?2,?3,1,?4,?5)",
                params![id, title, timestamp, cwd, root],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','x',1,?2)",
                params![id, timestamp],
            )
            .unwrap();
    }
    drop(connection);

    let all = String::from_utf8(list(&state, &[]).stdout).unwrap();
    assert!(all.contains("Workspace"), "{all}");
    assert!(all.contains("alpha"), "{all}");
    assert!(all.contains("beta"), "{all}");
    assert!(all.contains("work"), "{all}");

    let substring = String::from_utf8(list(&state, &["--workspace", "projects"]).stdout).unwrap();
    assert!(substring.contains("repo-a"), "{substring}");
    assert!(substring.contains("repo-b"), "{substring}");
    assert!(!substring.contains("dir "), "{substring}");

    let basename = String::from_utf8(list(&state, &["--workspace", "beta"]).stdout).unwrap();
    assert!(basename.contains("repo-b"), "{basename}");
    assert!(!basename.contains("repo-a"), "{basename}");

    let by_cwd = String::from_utf8(list(&state, &["--workspace", "work"]).stdout).unwrap();
    assert!(by_cwd.contains("dir"), "{by_cwd}");
    assert!(!by_cwd.contains("repo-a"), "{by_cwd}");

    let title = String::from_utf8(list(&state, &["--title", "ALPHA"]).stdout).unwrap();
    assert!(title.contains("repo-a"), "{title}");
    assert!(title.contains("dir"), "{title}");
    assert!(!title.contains("repo-b"), "{title}");

    let none = String::from_utf8(list(&state, &["--workspace", "missing"]).stdout).unwrap();
    assert_eq!(none, "No sessions found.\n");
}

#[test]
fn last_active_uses_relative_time() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, sequence INTEGER, timestamp REAL); \
             CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL, message_count INTEGER);",
        )
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    for (id, age, label) in [("recent", 10.0, "just now"), ("minutes", 120.0, "ago")] {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES(?1,'cli','T',?2,1)",
                params![id, now - age],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','x',1,?2)",
                params![id, now - age],
            )
            .unwrap();
        let output = String::from_utf8(list(&state, &["--all"]).stdout).unwrap();
        assert!(output.contains(label), "{output}");
    }
}

#[test]
fn zero_limit_returns_no_rows() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let connection = Connection::open(state.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, sequence INTEGER, timestamp REAL); \
             CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL, message_count INTEGER); \
             INSERT INTO session_metadata(session_id,source,title,started_at,message_count) VALUES('one','cli','One',1,1); \
             INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES('one','user','x',1,1);",
        )
        .unwrap();
    let output = list(&state, &["--limit", "0"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "No sessions found.\n"
    );
}

#[test]
fn preview_fills_missing_titles_and_numeric_filters_apply() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT,
            sequence INTEGER NOT NULL, active INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL,
            message_count INTEGER, tool_call_count INTEGER, input_tokens INTEGER,
            output_tokens INTEGER, actual_cost_usd REAL
         );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id,source,title,started_at,message_count,tool_call_count,input_tokens,output_tokens,actual_cost_usd)              VALUES('rich','cli',NULL,200,3,4,100,50,0.5)",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO messages(session_id,payload,sequence) VALUES('rich',?1,1)",
            params![r#"{"role":"user","content":"Preview text"}"#],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id,source,title,started_at,message_count,tool_call_count,input_tokens,output_tokens,actual_cost_usd)              VALUES('cheap','cli','Cheap',100,1,0,5,5,0.01)",
            [],
        )
        .unwrap();
    drop(connection);

    let all = String::from_utf8(list(&state, &[]).stdout).unwrap();
    assert!(all.contains("Preview text"), "{all}");
    assert!(all.contains("Cheap"), "{all}");

    let by_messages = String::from_utf8(list(&state, &["--min-messages", "2"]).stdout).unwrap();
    assert!(by_messages.contains("rich"), "{by_messages}");
    assert!(!by_messages.contains("cheap"), "{by_messages}");

    let by_tokens = String::from_utf8(list(&state, &["--max-tokens", "100"]).stdout).unwrap();
    assert!(by_tokens.contains("cheap"), "{by_tokens}");
    assert!(!by_tokens.contains("rich"), "{by_tokens}");

    let by_cost = String::from_utf8(list(&state, &["--min-cost", "0.1"]).stdout).unwrap();
    assert!(by_cost.contains("rich"), "{by_cost}");
    assert!(!by_cost.contains("cheap"), "{by_cost}");

    let by_tools = String::from_utf8(list(&state, &["--max-tool-calls", "0"]).stdout).unwrap();
    assert!(by_tools.contains("cheap"), "{by_tools}");
    assert!(!by_tools.contains("rich"), "{by_tools}");

    let none = String::from_utf8(list(&state, &["--min-messages", "10"]).stdout).unwrap();
    assert_eq!(none, "No sessions found.\n");
}

#[test]
fn metadata_filters_select_sessions() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT,
            sequence INTEGER NOT NULL, active INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL,
            ended_at REAL, message_count INTEGER, end_reason TEXT, cwd TEXT, model TEXT,
            billing_provider TEXT, user_id TEXT, chat_id TEXT, chat_type TEXT, git_branch TEXT
         );",
        )
        .unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    for (id, started, ended, reason, cwd, model, provider, user, chat, kind, branch) in [
        (
            "s1",
            now - 3600.0,
            now - 100.0,
            "complete",
            "/repo/alpha",
            "gpt-5",
            "openrouter",
            "u1",
            "c1",
            "dm",
            "main",
        ),
        (
            "s2",
            now - 7200.0,
            now - 200.0,
            "error",
            "/repo/beta",
            "claude",
            "anthropic",
            "u2",
            "c2",
            "group",
            "dev",
        ),
    ] {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,ended_at,message_count,end_reason,cwd,model,billing_provider,user_id,chat_id,chat_type,git_branch)                  VALUES(?1,'cli',?1,?2,?3,1,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![id, started, ended, reason, cwd, model, provider, user, chat, kind, branch],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id,payload,sequence) VALUES(?1,?2,1)",
                params![id, format!(r#"{{"role":"user","content":"{id}"}}"#)],
            )
            .unwrap();
    }
    drop(connection);

    let cases = [
        (vec!["--end-reason", "complete"], "s1", "s2"),
        (vec!["--cwd", "beta"], "s2", "s1"),
        (vec!["--model", "claude"], "s2", "s1"),
        (vec!["--provider", "openrouter"], "s1", "s2"),
        (vec!["--user", "u1"], "s1", "s2"),
        (vec!["--chat-id", "c2"], "s2", "s1"),
        (vec!["--chat-type", "group"], "s2", "s1"),
        (vec!["--branch", "main"], "s1", "s2"),
    ];
    for (arguments, kept, dropped) in cases {
        let text = String::from_utf8(list(&state, &arguments).stdout).unwrap();
        assert!(text.contains(kept), "{arguments:?}: {text}");
        assert!(!text.contains(dropped), "{arguments:?}: {text}");
    }

    let newer = String::from_utf8(list(&state, &["--newer-than", "1h"]).stdout).unwrap();
    assert!(newer.contains("s1"), "{newer}");
    assert!(newer.contains("s2"), "{newer}");

    let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(5000)).to_rfc3339();
    let after = String::from_utf8(list(&state, &["--after", &cutoff]).stdout).unwrap();
    assert!(after.contains("s1"), "{after}");
    assert!(!after.contains("s2"), "{after}");
    let before = String::from_utf8(list(&state, &["--before", &cutoff]).stdout).unwrap();
    assert!(before.contains("s2"), "{before}");
    assert!(!before.contains("s1"), "{before}");

    let invalid = list(&state, &["--newer-than", "not-a-time"]);
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("Invalid value for --newer-than"),
        "{}",
        String::from_utf8_lossy(&invalid.stderr)
    );
}

#[test]
fn archived_rows_hide_but_pinned_archived_and_null_source_rows_remain() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
            id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
            content TEXT, sequence INTEGER NOT NULL, timestamp REAL
         );
         CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL, ended_at REAL,
            message_count INTEGER NOT NULL DEFAULT 0, tool_call_count INTEGER NOT NULL DEFAULT 0,
            archived INTEGER NOT NULL DEFAULT 0, auto_archived INTEGER NOT NULL DEFAULT 0,
            pinned INTEGER NOT NULL DEFAULT 0
         );",
        )
        .unwrap();
    for (id, source, title, stamp, archived, pinned) in [
        ("archived", Some("cli"), "Archived", 300.0, 1, 0),
        ("null-source", None::<&str>, "Null source", 200.0, 0, 0),
        (
            "pinned-archived",
            Some("cli"),
            "Pinned archived",
            100.0,
            1,
            1,
        ),
    ] {
        connection.execute(
            "INSERT INTO session_metadata(session_id,source,title,started_at,message_count,archived,pinned) VALUES(?1,?2,?3,?4,1,?5,?6)",
            params![id, source, title, stamp, archived, pinned],
        ).unwrap();
        connection.execute(
            "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','hello',1,?2)",
            params![id, stamp],
        ).unwrap();
    }
    drop(connection);

    let listed = String::from_utf8(list(&state, &[]).stdout).unwrap();
    assert!(!listed.contains("archived\t"), "{listed}");
    assert!(!listed.contains("Archived"), "{listed}");
    assert!(listed.contains("null-source"), "{listed}");
    assert!(listed.contains("pinned-archived"), "{listed}");

    let cli_source = String::from_utf8(list(&state, &["--source", "cli"]).stdout).unwrap();
    assert!(cli_source.contains("null-source"), "{cli_source}");
    assert!(!cli_source.contains("Archived"), "{cli_source}");

    let stats = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(["--state-dir"])
        .arg(&state)
        .args(["sessions", "stats"])
        .output()
        .unwrap();
    let text = String::from_utf8(stats.stdout).unwrap();
    assert!(text.contains("cli:"), "{text}");
}

#[test]
fn hides_archived_rows_keeps_pins_and_counts_null_sources_as_cli() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    let path = state.join("sessions.sqlite3");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL, timestamp REAL
            );
            CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL,
                ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0, pinned INTEGER NOT NULL DEFAULT 0,
                auto_archived INTEGER NOT NULL DEFAULT 0
            );",
        )
        .unwrap();
    for (id, source, title, archived, pinned, stamp) in [
        ("null-source", None::<&str>, "Null source", 0, 0, 300.0),
        ("archived-row", Some("cli"), "Archived", 1, 0, 200.0),
        (
            "pinned-archived",
            Some("cli"),
            "Pinned archived",
            1,
            1,
            100.0,
        ),
    ] {
        connection
            .execute(
                "INSERT INTO session_metadata(session_id,source,title,started_at,message_count,archived,pinned) VALUES(?1,?2,?3,?4,1,?5,?6)",
                params![id, source, title, stamp, archived, pinned],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id,role,content,sequence,timestamp) VALUES(?1,'user','hello',1,?2)",
                params![id, stamp],
            )
            .unwrap();
    }
    drop(connection);

    let default = list(&state, &[]);
    assert!(
        default.status.success(),
        "{}",
        String::from_utf8_lossy(&default.stderr)
    );
    let text = String::from_utf8(default.stdout).unwrap();
    assert!(text.contains("null-source"), "{text}");
    assert!(text.contains("pinned-archived"), "{text}");
    assert!(!text.contains("archived-row"), "{text}");

    let source = list(&state, &["--source", "cli"]);
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
    let text = String::from_utf8(source.stdout).unwrap();
    assert!(text.contains("null-source"), "{text}");

    let stats = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(["--state-dir"])
        .arg(&state)
        .args(["sessions", "stats"])
        .output()
        .unwrap();
    assert!(
        stats.status.success(),
        "{}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let text = String::from_utf8(stats.stdout).unwrap();
    assert!(text.contains("cli: 1 sessions"), "{text}");
}
