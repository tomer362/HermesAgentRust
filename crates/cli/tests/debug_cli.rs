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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("logs/agent.log"),
        format!("2026-12-08 INFO agent token sk-{} here\n", "De2f".repeat(6)),
    )
    .unwrap();
    std::fs::write(profile.join("logs/errors.log"), "2026-12-08 ERROR boom\n").unwrap();
    profile
}

#[test]
fn local_share_prints_the_dump_and_redacted_log_tails() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let output = cli(&state, &["debug", "share", "--local", "--lines", "5"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("--- hermes dump ---"), "{text}");
    assert!(text.contains("--- agent.log (last 5 lines) ---"), "{text}");
    assert!(text.contains("--- errors.log (last 5 lines) ---"), "{text}");
    assert!(text.contains("ERROR boom"), "{text}");
    assert!(text.contains("«redacted:sk-…»"), "{text}");
    assert!(!text.contains("sk-De2f"), "{text}");

    let unredacted = stdout(&cli(
        &state,
        &["debug", "share", "--local", "--no-redact", "--lines", "5"],
    ));
    assert!(unredacted.contains("sk-De2f"), "{unredacted}");
}

#[test]
fn upload_and_delete_are_reported_as_unported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let upload = cli(&state, &["debug", "share"]);
    assert!(!upload.status.success());
    assert!(stderr(&upload).contains("upload is not ported"));

    let delete = cli(&state, &["debug", "delete", "https://paste.example/abc"]);
    assert!(!delete.status.success());
    assert!(stderr(&delete).contains("deletion is not ported"));
}

#[test]
fn missing_logs_leave_only_the_dump() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();

    let output = cli(&state, &["debug", "share", "--local"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("--- hermes dump ---"), "{text}");
    assert!(!text.contains("--- agent.log"), "{text}");
}
