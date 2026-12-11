#![forbid(unsafe_code)]
#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("PATH", path)
        .output()
        .unwrap()
}

fn tool(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn macos_uses_pngpaste_and_reports_upstream_tools_and_exit_codes() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let tools = temporary.path().join("tools");
    std::fs::create_dir_all(&tools).unwrap();
    tool(
        &tools,
        "pngpaste",
        "printf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\rIHDR' > \"$1\"",
    );
    let out = temporary.path().join("shots/mac.png");
    let output = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            out.to_str().unwrap(),
            "--json",
        ],
        &tools,
    );
    assert_eq!(output.status.code(), Some(0));
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["mime"], "image/png");
    assert!(std::fs::read(&out).unwrap().starts_with(b"\x89PNG"));

    let empty = temporary.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let missing = temporary.path().join("none.png");
    let no_tool = cli(
        &state,
        &[
            "clipboard",
            "image",
            "--out",
            missing.to_str().unwrap(),
            "--json",
        ],
        &empty,
    );
    assert_eq!(no_tool.status.code(), Some(3));
    let reply: serde_json::Value = serde_json::from_slice(&no_tool.stdout).unwrap();
    assert_eq!(reply["tools"], serde_json::json!(["pngpaste", "osascript"]));
}
