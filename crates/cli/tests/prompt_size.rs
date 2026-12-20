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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: test\nplatform_toolsets:\n  cli:\n    - todo\n    - memory\n",
    )
    .unwrap();
    std::fs::write(profile.join("SOUL.md"), "You are a concise test bot.\n").unwrap();
    profile
}

#[test]
fn reports_prompt_and_tool_schema_bytes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let output = cli(&state, &["prompt-size", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["platform"], "cli");
    assert!(payload["system_prompt"]["bytes"].as_u64().unwrap() > 0);
    assert!(payload["tools"]["count"].as_u64().unwrap() > 0);
    assert!(payload["tools"]["json_bytes"].as_u64().unwrap() > 0);
    let toolsets = payload["toolsets"].as_array().unwrap();
    let names = toolsets
        .iter()
        .filter_map(|group| group["toolset"].as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"todo"), "{payload}");
    assert!(names.contains(&"memory"), "{payload}");
    assert!(
        toolsets
            .iter()
            .all(|group| group["json_bytes"].as_u64().unwrap() > 0),
        "{payload}"
    );

    let text = stdout(&cli(&state, &["prompt-size"]));
    assert!(
        text.contains("Prompt size for platform 'cli' (offline):"),
        "{text}"
    );
    assert!(text.contains("System prompt:"), "{text}");
    assert!(text.contains("Tool schemas:"), "{text}");
    assert!(text.contains("Toolsets by size:"), "{text}");
    assert!(text.contains("todo"), "{text}");
    assert!(text.contains("memory"), "{text}");
}

#[test]
fn platform_flag_is_echoed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli(&state, &["prompt-size", "--platform", "telegram", "--json"]);
    assert!(output.status.success());
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["platform"], "telegram");
}

#[test]
fn platform_flag_resolves_that_platforms_toolsets() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: test\nplatform_toolsets:\n  cli:\n    - todo\n    - memory\n  telegram:\n    - todo\n",
    )
    .unwrap();
    let output = cli(&state, &["prompt-size", "--platform", "telegram", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(payload["platform"], "telegram");
    let toolsets = payload["toolsets"].as_array().unwrap();
    assert!(
        toolsets.iter().any(|row| row["toolset"] == "todo"),
        "{payload}"
    );
    assert!(
        !toolsets.iter().any(|row| row["toolset"] == "memory"),
        "{payload}"
    );
}
