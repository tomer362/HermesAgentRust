use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}").unwrap();
    profile
}

#[test]
fn list_reports_log_files_with_sizes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join("logs/agent.log"), "x".repeat(100)).unwrap();
    std::fs::write(profile.join("logs/errors.log"), "y".repeat(2048)).unwrap();
    let output = cli(&state, &["logs", "list"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Log files in"), "{text}");
    assert!(text.contains("agent.log"), "{text}");
    assert!(text.contains("100B"), "{text}");
    assert!(text.contains("errors.log"), "{text}");
    assert!(text.contains("2.0KB"), "{text}");
}

#[test]
fn tail_prints_the_last_lines_and_a_header() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let mut contents = String::new();
    for index in 0..100 {
        contents.push_str(&format!("line {index}\n"));
    }
    std::fs::write(profile.join("logs/agent.log"), contents).unwrap();
    let output = cli(&state, &["logs", "agent", "-n", "5"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("(last 5)"), "{text}");
    assert!(text.contains("line 99"), "{text}");
    assert!(text.contains("line 95"), "{text}");
    assert!(!text.contains("line 94"), "{text}");
}

#[test]
fn level_session_and_component_filters_keep_continuations() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let contents = "\
2026-12-07 10:00:00,000 INFO gateway.run: info sess_abc
2026-12-07 10:00:01,000 WARNING gateway.run: warn sess_abc
2026-12-07 10:00:02,000 ERROR gateway.run: error sess_abc
traceback continuation sess_abc
2026-12-07 10:00:03,000 DEBUG tools.terminal: debug sess_abc
";
    std::fs::write(profile.join("logs/agent.log"), contents).unwrap();

    let text = stdout(&cli(&state, &["logs", "agent", "--level", "WARNING"]));
    assert!(text.contains("warn sess_abc"), "{text}");
    assert!(text.contains("error sess_abc"), "{text}");
    assert!(text.contains("traceback continuation"), "{text}");
    assert!(!text.contains("info sess_abc"), "{text}");
    assert!(!text.contains("debug sess_abc"), "{text}");

    let text = stdout(&cli(&state, &["logs", "agent", "--component", "tools"]));
    assert!(text.contains("debug sess_abc"), "{text}");
    assert!(!text.contains("warn sess_abc"), "{text}");

    let text = stdout(&cli(&state, &["logs", "agent", "--session", "sess_abc"]));
    assert!(text.contains("error sess_abc"), "{text}");
}

#[test]
fn since_shows_only_recent_records() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let now = chrono::Local::now();
    let recent = now.format("%Y-%m-%d %H:%M:%S").to_string();
    let old = (now - chrono::Duration::hours(2))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let contents = format!(
        "{recent},000 INFO gateway.run: recent record\n{old},000 INFO gateway.run: old record\n"
    );
    std::fs::write(profile.join("logs/agent.log"), contents).unwrap();
    let text = stdout(&cli(&state, &["logs", "agent", "--since", "1h"]));
    assert!(text.contains("recent record"), "{text}");
    assert!(!text.contains("old record"), "{text}");
}

#[test]
fn unknown_names_and_missing_files_fail_with_actionable_text() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let unknown = cli(&state, &["logs", "nope"]);
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown log"));

    let missing = cli(&state, &["logs", "agent"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("log file not found"));

    std::fs::write(state.join("profiles/coder/logs/agent.log"), "line\n").unwrap();
    let bad_level = cli(&state, &["logs", "agent", "--level", "NOPE"]);
    assert!(!bad_level.status.success());
    assert!(String::from_utf8_lossy(&bad_level.stderr).contains("invalid --level"));

    let bad_since = cli(&state, &["logs", "agent", "--since", "soon"]);
    assert!(!bad_since.status.success());
    assert!(String::from_utf8_lossy(&bad_since.stderr).contains("invalid --since"));
}

#[test]
fn update_and_handoff_logs_read_the_home_directory() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(state.join("logs")).unwrap();
    std::fs::write(state.join("logs/update.log"), "home update line\n").unwrap();
    std::fs::write(
        state.join("logs/desktop-update-handoff.log"),
        "home handoff line\n",
    )
    .unwrap();
    std::fs::write(profile.join("logs/update.log"), "profile update line\n").unwrap();

    let update = stdout(&cli(&state, &["logs", "update"]));
    assert!(update.contains("home update line"), "{update}");
    assert!(!update.contains("profile update line"), "{update}");

    let handoff = stdout(&cli(&state, &["logs", "handoff"]));
    assert!(handoff.contains("home handoff line"), "{handoff}");
}

#[test]
fn list_includes_home_logs_for_named_profiles() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join("logs/agent.log"), "agent\n").unwrap();
    std::fs::create_dir_all(state.join("logs")).unwrap();
    std::fs::write(state.join("logs/update.log"), "update\n").unwrap();

    let output = stdout(&cli(&state, &["logs", "list"]));
    assert!(output.contains("agent.log"), "{output}");
    assert!(output.contains("Home logs in"), "{output}");
    assert!(output.contains("update.log"), "{output}");
}
