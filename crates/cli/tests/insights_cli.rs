use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::{Connection, params};
use serde_json::json;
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
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn db(profile: &Path) -> Connection {
    Connection::open(profile.join("sessions.sqlite3")).unwrap()
}

async fn session(profile: &Path, id: &str, messages: usize, source: Option<&str>, started: f64) {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(
            &(0..messages)
                .map(|index| Message::User {
                    content: format!("message {index}"),
                })
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    db(profile)
        .execute(
            "UPDATE session_metadata SET source = ?1, started_at = ?2, ended_at = ?2 + 600 WHERE session_id = ?3",
            params![source, started, id.as_str()],
        )
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn usage(
    profile: &Path,
    session_id: &str,
    model: &str,
    input: i64,
    output: i64,
    reasoning: i64,
    cost: f64,
    calls: i64,
) {
    db(profile)
        .execute(
            "INSERT INTO session_model_usage(session_id, model, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_tokens, reasoning_tokens, estimated_cost_usd, \
             actual_cost_usd, api_call_count, cost_status, cost_source) \
             VALUES(?1, ?2, ?3, ?4, 0, 0, ?5, ?6, 0, ?7, 'estimated', 'official_docs_snapshot')",
            params![session_id, model, input, output, reasoning, cost, calls],
        )
        .unwrap();
}

#[tokio::test]
async fn reports_overview_models_platforms_and_notable_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let now = now();
    session(&profile, "session-a", 1, Some("cli"), now - 100.0).await;
    session(&profile, "session-b", 2, Some("telegram"), now - 200.0).await;
    usage(&profile, "session-a", "deepseek-chat", 700, 300, 0, 0.5, 2);
    usage(
        &profile,
        "session-b",
        "openrouter/gpt-5",
        400,
        100,
        0,
        0.001,
        1,
    );

    let text = stdout(&cli(&state, &["insights"]));
    assert!(text.contains("Hermes Insights"), "{text}");
    assert!(text.contains("Last 30 days"), "{text}");
    assert!(text.contains("Sessions:          2"), "{text}");
    assert!(text.contains("Messages:        3"), "{text}");
    assert!(text.contains("Total tokens:      1,500"), "{text}");
    assert!(text.contains("Estimated:          ~$0.50"), "{text}");
    assert!(text.contains("deepseek-chat"), "{text}");
    // Model names drop the provider prefix, as upstream `_short_model`.
    assert!(text.contains("gpt-5"), "{text}");
    assert!(!text.contains("openrouter/gpt-5"), "{text}");
    assert!(text.contains("Platforms"), "{text}");
    assert!(text.contains("telegram"), "{text}");
    assert!(text.contains("Longest session"), "{text}");
    assert!(text.contains("Most messages"), "{text}");
    assert!(text.contains("10m"), "{text}");

    let filtered = stdout(&cli(&state, &["insights", "--source", "telegram"]));
    assert!(filtered.contains("Last 30 days (telegram)"), "{filtered}");
    assert!(filtered.contains("Sessions:          1"), "{filtered}");
    assert!(filtered.contains("Total tokens:      500"), "{filtered}");
    assert!(filtered.contains("gpt-5"), "{filtered}");
    assert!(!filtered.contains("deepseek-chat"), "{filtered}");
}

#[tokio::test]
async fn a_null_source_is_the_cli_platform() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "legacy", 1, None, now() - 50.0).await;
    let text = stdout(&cli(&state, &["insights", "--source", "cli"]));
    assert!(text.contains("Sessions:          1"), "{text}");
    let other = stdout(&cli(&state, &["insights", "--source", "telegram"]));
    assert!(
        other.contains("No sessions found in the last 30 days (source: telegram)."),
        "{other}"
    );
}

#[tokio::test]
async fn filters_by_started_at_and_excludes_reasoning_from_totals() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let now = now();
    // Started 40 days ago but ended just now: outside a 30-day window.
    session(&profile, "old-start", 1, Some("cli"), now - 40.0 * 86_400.0).await;
    db(&profile)
        .execute(
            "UPDATE session_metadata SET ended_at = ?1 WHERE session_id = 'old-start'",
            [now],
        )
        .unwrap();
    usage(&profile, "old-start", "deepseek-chat", 1000, 500, 0, 0.9, 1);
    session(&profile, "recent", 1, Some("cli"), now - 100.0).await;
    usage(&profile, "recent", "deepseek-chat", 10, 5, 50, 0.01, 1);

    let text = stdout(&cli(&state, &["insights", "--days", "30"]));
    assert!(text.contains("Sessions:          1"), "{text}");
    // 10 + 5; the 50 reasoning tokens are not added.
    assert!(text.contains("Total tokens:      15"), "{text}");
    let wide = stdout(&cli(&state, &["insights", "--days", "90"]));
    assert!(wide.contains("Total tokens:      1,515"), "{wide}");
    let none = stdout(&cli(&state, &["insights", "--days", "0"]));
    assert!(
        none.contains("No sessions found in the last 0 days."),
        "{none}"
    );
}

#[tokio::test]
async fn residual_session_totals_are_reconciled_per_model() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    session(&profile, "mixed", 1, Some("cli"), now() - 100.0).await;
    usage(&profile, "mixed", "deepseek-chat", 100, 50, 0, 0.1, 1);
    // The session aggregate is larger than the attributed rows: the remainder is attributed to
    // the session model (200 - 100 input, 80 - 50 output).
    db(&profile)
        .execute(
            "UPDATE session_metadata SET model = 'glm-4', input_tokens = 200, output_tokens = 80, \
             cache_read_tokens = 0, cache_write_tokens = 0, api_call_count = 3, estimated_cost_usd = 0.4 \
             WHERE session_id = 'mixed'",
            [],
        )
        .unwrap();
    let text = stdout(&cli(&state, &["insights"]));
    assert!(text.contains("Total tokens:      280"), "{text}");
    assert!(text.contains("deepseek-chat"), "{text}");
    assert!(text.contains("glm-4"), "{text}");
}

#[tokio::test]
async fn reports_tools_and_skills_from_tool_call_messages() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id: SessionId = "tools-1".parse().unwrap();
    let mut session = SqliteSession::open(profile.clone(), id.clone(), false)
        .await
        .unwrap();
    let call = |id: &str, name: &str, arguments| ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    };
    session
        .append(&[
            Message::User {
                content: "run tools".into(),
            },
            Message::AssistantToolCalls {
                calls: vec![
                    call("1", "terminal", json!({"command": "ls"})),
                    call("2", "terminal", json!({"command": "pwd"})),
                    call("3", "memory", json!({})),
                    call("4", "skill_view", json!({"name": "alpha"})),
                    call("5", "skill_manage", json!({"name": "alpha"})),
                    // Upstream reads only `name`: a `skill` key is not a skill reference.
                    call("6", "skill_manage", json!({"skill": "beta"})),
                ],
                content: None,
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    db(&profile)
        .execute(
            "UPDATE session_metadata SET source = 'cli', started_at = ?1 WHERE session_id = ?2",
            params![now() - 60.0, id.as_str()],
        )
        .unwrap();
    let text = stdout(&cli(&state, &["insights"]));
    assert!(text.contains("Top Tools"), "{text}");
    assert!(text.contains("terminal"), "{text}");
    assert!(text.contains("33.3%"), "{text}");
    assert!(text.contains("Top Skills"), "{text}");
    assert!(text.contains("alpha"), "{text}");
    assert!(!text.contains("beta"), "{text}");
    assert!(
        text.contains("Distinct skills: 1  Loads: 1  Edits: 1"),
        "{text}"
    );
    assert!(text.contains("Peak hours:"), "{text}");
    assert!(text.contains("Active days: 1"), "{text}");
}

#[test]
fn a_missing_store_reports_no_session_data_and_creates_nothing() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let text = stdout(&cli(&state, &["insights"]));
    assert_eq!(text, "  No session data yet.\n");
    assert!(!state.join("profiles/coder/sessions.sqlite3").exists());
}
