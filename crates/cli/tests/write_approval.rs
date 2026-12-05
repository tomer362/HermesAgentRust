#![forbid(unsafe_code)]

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

/// Run one `write_file` call in a single-query session.
fn write(config: &str, yolo: Option<&str>, path: &str) -> (Value, bool) {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let home = root.join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(root.join("state")).unwrap();
    std::fs::write(root.join("state/config.yaml"), config).unwrap();
    let fixture = root.join("replies.json");
    std::fs::write(
        &fixture,
        json!([
            {"reply":{"type":"tool_calls","calls":[
                {"id":"w","name":"write_file","arguments":{"path":path,"content":"x"}}
            ]}},
            {"reply":{"type":"text","chunks":["done"]}}
        ])
        .to_string(),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("HERMES_YOLO_MODE");
    if let Some(value) = yolo {
        command.env("HERMES_YOLO_MODE", value);
    }
    let run = |command: &mut Command, arguments: &[&str]| {
        let output = command
            .arg("--state-dir")
            .arg(root.join("state"))
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let out = run(
        &mut command,
        &[
            "chat",
            "-q",
            "go",
            "--fixture",
            fixture.to_str().unwrap(),
            "--toolset",
            "file",
            "--workspace",
            home.to_str().unwrap(),
            "--json",
        ],
    );
    let committed: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
    let mut transcript = Command::new(env!("CARGO_BIN_EXE_hermes"));
    let json = run(
        &mut transcript,
        &["transcript", committed["session_id"].as_str().unwrap()],
    );
    let messages: Vec<Value> = serde_json::from_str(&json).unwrap();
    let result = messages
        .into_iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    (result, Path::new(&home).join(path).exists())
}

fn error(result: &Value) -> Option<String> {
    let content: Value = serde_json::from_str(result["content"].as_str().unwrap()).ok()?;
    content["error"].as_str().map(str::to_owned)
}

#[test]
fn workspace_write_follows_the_selected_approval_settings() {
    for (config, yolo, approved) in [
        ("{}\n", None, false),
        ("approvals: {mode: smart}\n", None, false),
        ("approvals: {mode: manual}\n", None, false),
        (
            "approvals: {cron_mode: approve, unattended_mode: approve}\n",
            None,
            false,
        ),
        ("approvals: {single_query_mode: 'off'}\n", None, true),
        ("approvals: {single_query_mode: off}\n", None, false),
        ("approvals: {mode: off}\n", None, true),
        (
            "approvals: {mode: manual, single_query_mode: ' Allow '}\n",
            None,
            true,
        ),
        ("{}\n", Some("on"), true),
        ("{}\n", Some("0"), false),
    ] {
        let (result, exists) = write(config, yolo, "notes.txt");
        assert_eq!(error(&result).is_none(), approved, "{config} {yolo:?}");
        assert_eq!(exists, approved, "{config} {yolo:?}");
        if !approved {
            assert_eq!(result["effect_disposition"], "none");
        }
    }
}
