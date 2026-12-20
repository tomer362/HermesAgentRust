#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

#[test]
fn pause_and_resume_manage_the_sentinel() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let paused = cli(&state, &["pause", "--reason", "maintenance"]);
    assert!(
        paused.status.success(),
        "{}",
        String::from_utf8_lossy(&paused.stderr)
    );
    let text = stdout(&paused);
    assert!(
        text.contains("Hermes paused \u{2014} reason: maintenance"),
        "{text}"
    );
    assert!(text.contains("sentinel:"), "{text}");
    let sentinel = profile.join("ESTOP");
    assert!(sentinel.is_file());
    let body: Value = serde_json::from_str(&std::fs::read_to_string(&sentinel).unwrap()).unwrap();
    assert_eq!(body["reason"], "maintenance");
    assert!(body["engaged_at"].as_str().unwrap().contains("+00:00"));

    let again = cli(&state, &["pause"]);
    assert!(again.status.success());
    assert!(
        stdout(&again).contains("Still paused"),
        "{}",
        stdout(&again)
    );
    let body: Value = serde_json::from_str(&std::fs::read_to_string(&sentinel).unwrap()).unwrap();
    assert_eq!(body["reason"], Value::Null);

    let resumed = cli(&state, &["resume"]);
    assert!(resumed.status.success());
    assert!(
        stdout(&resumed).contains("Hermes resumed \u{2014} dispatch picks up on the next tick."),
        "{}",
        stdout(&resumed)
    );
    assert!(!sentinel.exists());

    let not_paused = cli(&state, &["resume"]);
    assert!(not_paused.status.success());
    assert!(
        stdout(&not_paused).contains("Hermes is not paused (no sentinel at"),
        "{}",
        stdout(&not_paused)
    );
}

#[test]
fn fleet_root_sentinel_is_honored_and_removed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(state.join("ESTOP"), r#"{"reason":"fleet"}"#).unwrap();

    let paused = cli(&state, &["pause"]);
    assert!(paused.status.success(), "{}", stderr(&paused));
    assert!(
        stdout(&paused).contains("Still paused"),
        "{}",
        stdout(&paused)
    );
    assert!(profile.join("ESTOP").is_file());

    let resumed = cli(&state, &["resume"]);
    assert!(resumed.status.success());
    assert!(!profile.join("ESTOP").exists());
    assert!(!state.join("ESTOP").exists());
}

#[test]
fn cron_dispatch_is_held_while_paused() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"[{"id":"job-1","prompt":"hi","enabled":true,"schedule":{"kind":"interval","minutes":60},"next_run_at":"2030-01-01T10:00:00+00:00"}]"#,
    )
    .unwrap();
    std::fs::write(profile.join("ESTOP"), "{}").unwrap();

    let tick = cli(
        &state,
        &[
            "cron",
            "tick",
            "--enable-scheduler-tick",
            "--confirm-python-scheduler-stopped",
            "--now",
            "2030-01-01T10:00:00Z",
        ],
    );
    assert!(tick.status.success(), "{}", stderr(&tick));
    assert!(
        stdout(&tick).contains("Hermes is paused"),
        "{}",
        stdout(&tick)
    );
    assert!(!profile.join("sessions.sqlite3").exists());

    let run = cli(
        &state,
        &["cron", "run", "job-1", "--confirm-python-scheduler-stopped"],
    );
    assert!(run.status.success(), "{}", stderr(&run));
    assert!(
        stdout(&run).contains("Hermes is paused"),
        "{}",
        stdout(&run)
    );
    assert!(!profile.join("sessions.sqlite3").exists());
}
