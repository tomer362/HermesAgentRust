#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], envs: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().unwrap()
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

fn imported_id(text: &str) -> String {
    text.lines()
        .find(|line| line.starts_with("\u{2713} Imported "))
        .and_then(|line| line.rsplit_once(" as "))
        .map(|(_, id)| id.trim().to_owned())
        .unwrap_or_else(|| panic!("no imported session id in {text}"))
}

fn messages(profile: &Path, session_id: &str) -> Vec<Value> {
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    let mut statement = connection
        .prepare("SELECT payload FROM messages WHERE session_id = ?1 ORDER BY sequence")
        .unwrap();
    statement
        .query_map([session_id], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|payload| serde_json::from_str(&payload.unwrap()).unwrap())
        .collect()
}

fn metadata(profile: &Path, session_id: &str) -> (String, Option<String>, Option<String>, i64) {
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .query_row(
            "SELECT source, cwd, title, message_count FROM session_metadata WHERE session_id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
}

#[test]
fn imports_a_claude_session_with_merged_turns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let foreign = temporary.path().join("claude.jsonl");
    let workspace = temporary.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let cwd = serde_json::to_string(workspace.to_str().unwrap()).unwrap();
    let contents = format!(
        concat!(
            r#"{{"type":"summary","summary":"A summary"}}"#,
            "\n",
            r#"{{"type":"user","cwd":{cwd},"sessionId":"claude-1","message":{{"role":"user","content":"Hello from Claude"}}}}"#,
            "\n",
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"Hi there"}},{{"type":"tool_use","name":"Read"}}]}}}}"#,
            "\n",
            r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","content":"ignored"}}]}}}}"#,
            "\n",
            r#"{{"type":"user","message":{{"role":"user","content":"<system-reminder>hidden</system-reminder>"}}}}"#,
            "\n",
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"Second reply"}}]}}}}"#,
            "\n",
        ),
        cwd = cwd,
    );
    std::fs::write(&foreign, contents).unwrap();

    let output = cli(
        &state,
        &[
            "sessions",
            "import",
            "--from",
            "claude",
            foreign.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("\u{2713} Imported Claude Code session as "),
        "{text}"
    );
    assert!(text.contains("hermes --resume "), "{text}");
    let id = imported_id(&text);

    let messages = messages(&profile, &id);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "Hello from Claude");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"],
        "Hi there\n\n[ran tool: Read]\n\nSecond reply"
    );
    let (source, cwd, title, count) = metadata(&profile, &id);
    assert_eq!(source, "cli");
    assert_eq!(cwd.as_deref(), workspace.to_str());
    assert_eq!(
        title.as_deref(),
        Some("Imported from Claude Code: Hello from Claude")
    );
    assert_eq!(count, 2);
}

#[test]
fn imports_a_codex_session_and_stubs_a_leading_assistant_turn() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let foreign = temporary.path().join("rollout-codex.jsonl");
    std::fs::write(
        &foreign,
        concat!(
            r#"{"type":"session_meta","payload":{"cwd":"/tmp","session_id":"cx-1"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":"Starting reply"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"Codex asks"}}"#,
            "\n",
        ),
    )
    .unwrap();

    let output = cli(
        &state,
        &[
            "sessions",
            "import",
            "--from",
            "codex",
            foreign.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("\u{2713} Imported Codex CLI session as "),
        "{text}"
    );
    let id = imported_id(&text);

    let messages = messages(&profile, &id);
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"],
        "(imported conversation begins with an assistant reply)"
    );
    assert_eq!(
        messages[1]["content"],
        "Starting reply\n\n[ran tool: shell]"
    );
    assert_eq!(messages[2]["content"], "Codex asks");
}

#[test]
fn missing_inferable_and_empty_files_report_errors() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let missing = cli(&state, &["sessions", "import", "/nope.jsonl"], &[]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stdout(&missing).contains("Error: file not found: /nope.jsonl"),
        "{}",
        stdout(&missing)
    );

    let unknown = temporary.path().join("random.jsonl");
    std::fs::write(&unknown, "{}\n").unwrap();
    let uninferable = cli(
        &state,
        &["sessions", "import", unknown.to_str().unwrap()],
        &[],
    );
    assert_eq!(uninferable.status.code(), Some(1));
    assert!(
        stdout(&uninferable).contains("Cannot infer source from path"),
        "{}",
        stdout(&uninferable)
    );

    let empty = temporary.path().join("empty-claude.jsonl");
    std::fs::write(
        &empty,
        r#"{"type":"user","message":{"role":"user","content":"<system-reminder>x</system-reminder>"}}"#,
    )
    .unwrap();
    let no_turns = cli(
        &state,
        &[
            "sessions",
            "import",
            "--from",
            "claude",
            empty.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(no_turns.status.code(), Some(1));
    assert!(
        stdout(&no_turns).contains("No user/assistant conversation turns found"),
        "{}",
        stdout(&no_turns)
    );
}

#[test]
fn picker_lists_discovered_sessions_and_honors_env_roots() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let claude_root = temporary.path().join("claude-config");
    let codex_root = temporary.path().join("codex-home");
    std::fs::create_dir_all(claude_root.join("projects/demo")).unwrap();
    std::fs::create_dir_all(&codex_root).unwrap();
    std::fs::write(
        claude_root.join("projects/demo/session.jsonl"),
        concat!(
            r#"{"type":"user","cwd":"/tmp","message":{"role":"user","content":"Discover me"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":"Found"}}"#,
            "\n",
        ),
    )
    .unwrap();

    let discovered = cli(
        &state,
        &["sessions", "import"],
        &[
            ("CLAUDE_CONFIG_DIR", &claude_root),
            ("CODEX_HOME", &codex_root),
        ],
    );
    assert!(
        discovered.status.success(),
        "{}",
        String::from_utf8_lossy(&discovered.stderr)
    );
    let text = stdout(&discovered);
    assert!(text.contains("Foreign sessions (newest first):"), "{text}");
    assert!(text.contains("[Claude Code] Discover me"), "{text}");
    assert!(text.contains("Non-interactive terminal"), "{text}");

    let empty = temporary.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let none = cli(
        &state,
        &["sessions", "import"],
        &[("CLAUDE_CONFIG_DIR", &empty), ("CODEX_HOME", &empty)],
    );
    assert!(none.status.success());
    assert!(
        stdout(&none).contains("No Claude Code or Codex CLI sessions found on this machine."),
        "{}",
        stdout(&none)
    );
}

#[test]
fn imports_codex_and_refuses_directory_paths() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let foreign = temporary.path().join("rollout-codex.jsonl");
    std::fs::write(
        &foreign,
        concat!(
            r#"{"type":"session_meta","payload":{"cwd":"/tmp","session_id":"cx-2"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":"Hello Codex"}}"#,
            "\n",
        ),
    )
    .unwrap();
    let output = cli(
        &state,
        &[
            "sessions",
            "import",
            "--from",
            "codex",
            foreign.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout(&output).contains("\u{2713} Imported Codex CLI session as "),
        "{}",
        stdout(&output)
    );
    let directory = cli(
        &state,
        &["sessions", "import", temporary.path().to_str().unwrap()],
        &[],
    );
    assert_eq!(directory.status.code(), Some(1));
    assert!(
        stdout(&directory).contains("file not found"),
        "{}",
        stdout(&directory)
    );
}
