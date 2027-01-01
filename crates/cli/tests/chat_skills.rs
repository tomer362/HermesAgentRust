#![forbid(unsafe_code)]

//! Interactive `chat` offers the skills toolset by default (`platform_toolsets.cli`).

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

const SKILL: &str =
    "---\nname: demo\ndescription: Use when demoing. Shows things.\n---\n# Demo\nStep one.\n";

fn run(config: Option<&str>, replies: Value, extra: &[&str]) -> (TempDir, Vec<Value>) {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::create_dir(dir.path().join("home")).unwrap();
    if let Some(config) = config {
        std::fs::write(state.join("config.yaml"), config).unwrap();
    }
    let path = dir.path().join("replies.json");
    std::fs::write(&path, replies.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HOME", dir.path().join("home"))
        .arg("--state-dir")
        .arg(&state)
        .args(["chat", "--fixture"])
        .arg(&path)
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"go\n/status\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let session = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("Session ID: ").map(str::to_owned))
        .unwrap();
    let transcript = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args(["transcript", &session])
        .output()
        .unwrap();
    let messages = serde_json::from_slice(&transcript.stdout).unwrap();
    (dir, messages)
}

fn tool_replies() -> Value {
    json!([
        {"reply":{"type":"tool_calls","calls":[
            {"id":"c1","name":"skill_manage","arguments":{"action":"create","name":"demo","content":SKILL}}
        ]}},
        {"reply":{"type":"tool_calls","calls":[
            {"id":"c2","name":"skills_list","arguments":{}}
        ]}},
        {"reply":{"type":"text","chunks":["done"]}}
    ])
}

fn tool_results(messages: &[Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn chat_offers_skills_tools_by_default() {
    let (dir, messages) = run(None, tool_replies(), &[]);
    let results = tool_results(&messages);
    assert_eq!(results.len(), 2, "{messages:?}");
    assert!(results[1].contains("demo"), "{}", results[1]);
    assert!(dir.path().join("state/skills/demo/SKILL.md").exists());
}

#[test]
fn skills_platform_comes_from_the_profile_dotenv() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    std::fs::create_dir_all(state.join("skills/demo")).unwrap();
    std::fs::write(
        state.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Use when demoing.\n---\n# Demo\n",
    )
    .unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "skills:\n  platform_disabled:\n    telegram: [demo]\n",
    )
    .unwrap();
    std::fs::write(state.join(".env"), "HERMES_PLATFORM=telegram\n").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_remove("HERMES_PLATFORM")
        .env_remove("HERMES_SESSION_PLATFORM")
        .arg("--state-dir")
        .arg(&state)
        .args(["skills", "list", "--enabled-only", "--json"]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(listed, json!([]));
}

#[test]
fn platform_toolsets_can_turn_skills_off() {
    let (dir, _) = run(
        Some("platform_toolsets:\n  cli: [todo]\n"),
        tool_replies(),
        &[],
    );
    assert!(!dir.path().join("state/skills/demo/SKILL.md").exists());
}

#[test]
fn staged_skill_write_is_reviewed_and_approved_in_chat() {
    let (dir, _) = run(
        Some("skills:\n  write_approval: true\n"),
        tool_replies(),
        &[],
    );
    let state = dir.path().join("state");
    let skill_file = state.join("skills/demo/SKILL.md");
    assert!(!skill_file.exists());
    let pending: Vec<_> = std::fs::read_dir(state.join("pending/skills"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(pending.len(), 1, "{pending:?}");
    let id = pending[0].file_stem().unwrap().to_str().unwrap().to_owned();

    let replies = dir.path().join("empty.json");
    std::fs::write(&replies, "[]").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HOME", dir.path().join("home"))
        .arg("--state-dir")
        .arg(&state)
        .args(["chat", "--fixture"])
        .arg(&replies)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("/skills pending\n/skills approve {id}\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(out.contains(&id), "{out}");
    assert!(out.contains("Approved 1 skills write(s)."), "{out}");
    assert!(skill_file.exists());
    assert!(!pending[0].exists());
}

#[test]
fn explicit_toolset_flag_replaces_the_default() {
    let (dir, _) = run(None, tool_replies(), &["--toolset", "todo"]);
    assert!(!dir.path().join("state/skills/demo/SKILL.md").exists());
}

#[test]
fn slash_skills_list_reports_untrusted_project_skills_notice() {
    let dir = TempDir::new().unwrap();
    let state = dir.path().join("state");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join(".hermes/skills/demo")).unwrap();
    std::fs::write(
        repo.join(".hermes/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: repo demo\n---\n# Demo\n",
    )
    .unwrap();
    let replies = dir.path().join("replies.json");
    std::fs::write(&replies, "[]").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .current_dir(&repo)
        .env("HOME", &home)
        .arg("--state-dir")
        .arg(&state)
        .args(["chat", "--fixture"])
        .arg(&replies)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"/skills list\n").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let canonical = repo.canonicalize().unwrap();
    assert!(
        stdout.contains("◆ 1 project skill(s) found in")
            && stdout.contains(&canonical.display().to_string()),
        "stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("hermes skills trust"), "stdout={stdout}");
}
