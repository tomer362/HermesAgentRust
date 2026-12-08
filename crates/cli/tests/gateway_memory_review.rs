use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::{Value, json};
use tempfile::tempdir;

const KEY: &str = "synthetic-gateway-key-32-characters";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_gateway(state: &Path, write_approval: bool) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    // The provider is unreachable: review commands must never start a model turn.
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  base_url: http://127.0.0.1:1/v1/\nmemory:\n  write_approval: {write_approval}\n"
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret")
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder", "gateway"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout.take(512))
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (child, base)
}

fn stage(state: &Path, id: &str, content: &str) {
    let directory = state.join("profiles/coder/pending/memory");
    std::fs::create_dir_all(&directory).unwrap();
    let record = json!({"id": id, "summary": format!("add {id}"), "created_at": 1.0,
        "payload": {"action": "add", "target": "memory", "content": content}});
    std::fs::write(directory.join(format!("{id}.json")), record.to_string()).unwrap();
}

async fn command(base: &str, text: &str) -> String {
    let response: Value = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":text}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    response["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_else(|| panic!("no reply in {response}"))
        .to_owned()
}

#[tokio::test]
async fn approve_replays_the_staged_write_even_with_the_gate_off() {
    let state = tempdir().unwrap();
    stage(state.path(), "aaa", "likes tea");
    let (_child, base) = start_gateway(state.path(), false);
    let listing = command(&base, "/memory pending").await;
    assert!(listing.contains("Pending memory writes (1):"), "{listing}");
    assert_eq!(
        command(&base, "/memory approve aaa").await,
        "Approved 1 memory write(s)."
    );
    let stored =
        std::fs::read_to_string(state.path().join("profiles/coder/memories/MEMORY.md")).unwrap();
    assert!(stored.contains("likes tea"));
    assert!(
        !state
            .path()
            .join("profiles/coder/pending/memory/aaa.json")
            .exists()
    );
}

#[tokio::test]
async fn reject_and_unknown_replies() {
    let state = tempdir().unwrap();
    stage(state.path(), "bbb", "x");
    let (_child, base) = start_gateway(state.path(), true);
    assert_eq!(
        command(&base, "/memory reject bbb").await,
        "Rejected pending memory write 'bbb'."
    );
    assert_eq!(
        command(&base, "/memory reject bbb").await,
        "No pending memory write with id 'bbb'."
    );
    assert_eq!(
        command(&base, "/memory diff bbb").await,
        "Unknown /memory subcommand. Use: pending, approve <id>, reject <id>, approval <on|off>."
    );
}

#[tokio::test]
async fn approval_toggle_persists_to_the_profile_config() {
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), false);
    assert!(
        command(&base, "/memory approval")
            .await
            .starts_with("memory.write_approval = off")
    );
    assert_eq!(
        command(&base, "/memory approval on").await,
        "memory.write_approval set to 'on'."
    );
    let config = std::fs::read_to_string(state.path().join("profiles/coder/config.yaml")).unwrap();
    assert!(config.contains("write_approval: true"), "{config}");
    assert!(
        command(&base, "/memory approval")
            .await
            .starts_with("memory.write_approval = on")
    );
}
