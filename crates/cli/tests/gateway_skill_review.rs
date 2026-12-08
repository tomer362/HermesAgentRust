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
            "model:\n  default: profile-model\n  base_url: http://127.0.0.1:1/v1/\nskills:\n  write_approval: {write_approval}\n"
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

fn stage(state: &Path, id: &str, payload: Value) {
    let directory = state.join("profiles/coder/pending/skills");
    std::fs::create_dir_all(&directory).unwrap();
    let record =
        json!({"id": id, "summary": format!("create {id}"), "created_at": 1.0, "payload": payload});
    std::fs::write(directory.join(format!("{id}.json")), record.to_string()).unwrap();
}

fn create(name: &str, body: &str) -> Value {
    json!({"action": "create", "name": name,
        "content": format!("---\nname: {name}\ndescription: Demo skill\n---\n{body}\n")})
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
async fn gate_off_without_staged_writes_gets_the_notice() {
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), false);
    let reply = command(&base, "/skills pending").await;
    assert!(reply.starts_with("Skill write approval is off (skills.write_approval)."));
    // `approval` is still answered while the gate is off.
    let reply = command(&base, "/skills approval").await;
    assert!(reply.contains("skills.write_approval = off"));
}

#[tokio::test]
async fn staged_writes_stay_reviewable_after_the_gate_is_off() {
    let state = tempdir().unwrap();
    stage(state.path(), "aaa", create("demo", "hello"));
    let (_child, base) = start_gateway(state.path(), false);
    let listing = command(&base, "/skills pending").await;
    assert!(listing.contains("Pending skills writes (1):"), "{listing}");
    assert!(command(&base, "/skills diff aaa").await.contains("hello"));
    let approved = command(&base, "/skills approve aaa").await;
    assert_eq!(approved, "Approved 1 skills write(s).");
    assert!(
        state
            .path()
            .join("profiles/coder/skills/demo/SKILL.md")
            .is_file()
    );
    assert!(
        !state
            .path()
            .join("profiles/coder/pending/skills/aaa.json")
            .exists()
    );
}

#[tokio::test]
async fn reject_unknown_and_missing_ids_use_the_shared_replies() {
    let state = tempdir().unwrap();
    stage(state.path(), "bbb", create("other", "x"));
    let (_child, base) = start_gateway(state.path(), true);
    assert_eq!(
        command(&base, "/skills reject bbb").await,
        "Rejected pending skills write 'bbb'."
    );
    assert_eq!(
        command(&base, "/skills diff nope").await,
        "No pending skill write with id 'nope'."
    );
    assert!(
        command(&base, "/skills search foo")
            .await
            .starts_with("Unknown /skills subcommand on this platform.")
    );
}

#[tokio::test]
async fn long_diffs_are_truncated_for_chat() {
    let state = tempdir().unwrap();
    stage(state.path(), "big", create("big", &"y".repeat(5000)));
    let (_child, base) = start_gateway(state.path(), true);
    let reply = command(&base, "/skills diff big").await;
    assert!(reply.ends_with("\n… (truncated — full diff in ~/.hermes/pending/skills/big.json)"));
    let head = reply.split("\n… (truncated").next().unwrap();
    assert_eq!(head.chars().count(), 3000);
}
