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

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn verdicts_and_exit_codes_follow_the_guards() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");

    let safe = cli(&state, &["approvals", "test", "ls", "-la"]);
    assert!(safe.status.success());
    assert!(stdout(&safe).contains("verdict : allow"));

    let dangerous = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert_eq!(dangerous.status.code(), Some(2));
    assert!(stdout(&dangerous).contains("verdict : ask-approval"));

    let hardline = cli(&state, &["approvals", "test", "--", "rm", "-rf", "/"]);
    assert_eq!(hardline.status.code(), Some(3));
    assert!(stdout(&hardline).contains("verdict : hardline-deny"));
    assert!(stdout(&hardline).contains("hardline"));
}

#[test]
fn allowlist_and_mode_off_bypass_dangerous_patterns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "command_allowlist:\n  - sudo -s\n");
    let allowed = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(allowed.status.success());
    let text = stdout(&allowed);
    assert!(text.contains("verdict : allow"), "{text}");
    assert!(text.contains("matches command_allowlist"), "{text}");

    let profile = state.join("profiles/coder");
    std::fs::write(profile.join("config.yaml"), "approvals:\n  mode: off\n").unwrap();
    let bypass = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(bypass.status.success());
    assert!(stdout(&bypass).contains("approval bypass active"));

    std::fs::write(
        profile.join("config.yaml"),
        "approvals:\n  mode: off\ncommand_allowlist:\n  - sudo -s\n",
    )
    .unwrap();
    let hardline = cli(&state, &["approvals", "test", "--", "rm", "-rf", "/"]);
    assert_eq!(hardline.status.code(), Some(3));
}

#[test]
fn json_output_reports_the_verdict() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(&state, &["approvals", "test", "--json", "sudo", "-s"]);
    assert_eq!(output.status.code(), Some(2));
    let data: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(data["verdict"], "ask-approval");
    assert_eq!(data["exit_code"], 2);
    assert!(data["detail"].as_str().unwrap().contains("dangerous"));
}

#[test]
fn profile_env_yolo_mode_bypasses_dangerous_patterns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "model:\n  default: test\n");
    std::fs::write(profile.join(".env"), "HERMES_YOLO_MODE=true\n").unwrap();
    let output = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("verdict : allow"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn container_backend_skips_guards_and_trace_is_listed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(
        &state,
        &["approvals", "test", "--env-type", "docker", "sudo", "-s"],
    );
    assert!(output.status.success());
    assert!(stdout(&output).contains("isolated container backend"));
    let text = stdout(&cli(&state, &["approvals", "test", "ls"]));
    assert!(text.contains("normalized trace"), "{text}");
    assert!(text.contains("  - ls"), "{text}");
}
