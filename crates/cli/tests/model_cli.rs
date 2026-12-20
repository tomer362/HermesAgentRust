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
fn shows_the_current_model_and_registered_providers() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "model:\n  default: safe-model\n  provider: openrouter\n",
    );
    let output = cli(&state, &["model"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Current model:    safe-model"), "{text}");
    assert!(text.contains("Current provider: openrouter"), "{text}");
    assert!(text.contains("Registered providers:"), "{text}");
    assert!(text.contains("deepseek"), "{text}");
    assert!(text.contains("router"), "{text}");
    assert!(text.contains("lmstudio"), "{text}");
    assert!(!text.contains("not ported"), "{text}");
}

#[test]
fn defaults_and_refresh_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(&state, &["model", "--refresh"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Current model:    (not set)"), "{text}");
    assert!(text.contains("Current provider: (auto)"), "{text}");
    assert!(text.contains("Live model-catalog refresh"), "{text}");
}
