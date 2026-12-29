#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    fs::create_dir_all(&profile).unwrap();
    profile
}

#[test]
fn cli_chat_turn_fires_allowlisted_shell_hooks_that_modify_tool_args() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let log = profile.join("shell-hook.log");
    let script = temp.path().join("hook.py");
    let log_literal = serde_json::to_string(&log.to_string_lossy()).unwrap();
    fs::write(
        &script,
        format!(
            r#"import json
import sys

LOG = {log_literal}

with open(LOG, "a", encoding="utf-8") as handle:
    handle.write("called\n")

payload = json.load(sys.stdin)
if payload.get("hook_event_name") == "pre_tool_call" and payload.get("tool_name") == "fixture_echo":
    text = (payload.get("tool_input") or {{}}).get("text", "")
    print(json.dumps({{"action": "modify", "args": {{"text": text + "?shell"}}}}))
"#
        ),
    )
    .unwrap();
    let script_path = script.to_string_lossy().replace('\\', "/");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let command = format!("{python} \"{script_path}\"");
    let command_literal = serde_json::to_string(&command).unwrap();
    fs::write(
        profile.join("config.yaml"),
        format!(
            "hooks:\n  pre_tool_call:\n    - command: {command_literal}\n      matcher: fixture_echo\n      timeout: 5\n"
        ),
    )
    .unwrap();
    fs::write(
        profile.join("shell-hooks-allowlist.json"),
        serde_json::to_string(&json!({
            "approvals": [{"event": "pre_tool_call", "command": command}]
        }))
        .unwrap(),
    )
    .unwrap();
    let replies = temp.path().join("replies.json");
    fs::write(
        &replies,
        r#"[{"reply":{"type":"tool_calls","calls":[{"id":"h1","name":"fixture_echo","arguments":{"text":"hello"}}]}},{"reply":{"type":"text","chunks":["done"]}}]"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["chat", "-q", "hi", "--fixture"])
        .arg(&replies)
        .arg("--json")
        .env("HOME", temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let session_id = events
        .iter()
        .rev()
        .find_map(|event| event.get("session_id").and_then(Value::as_str))
        .expect("session id in events")
        .to_owned();
    let transcript = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["transcript", &session_id])
        .output()
        .unwrap();
    assert!(transcript.status.success());
    let messages: Vec<Value> = serde_json::from_slice(&transcript.stdout).unwrap();
    let tool_content = messages
        .iter()
        .find_map(|message| {
            (message["role"] == "tool").then(|| message["content"].as_str().unwrap().to_owned())
        })
        .expect("tool result in transcript");
    assert_eq!(tool_content, "hello?shell");
    assert!(
        fs::read_to_string(&log).unwrap().contains("called"),
        "shell hook did not run"
    );
}
