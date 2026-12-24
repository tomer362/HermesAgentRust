#![forbid(unsafe_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_owned();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(root.join("state")).unwrap();
        std::fs::write(root.join("state/config.yaml"), config).unwrap();
        Self {
            _dir: dir,
            root,
            home,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env("HOME", &self.home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(self.root.join("state"));
        command
    }

    fn replies(&self, replies: &[Value]) -> PathBuf {
        let path = self.root.join("replies.json");
        std::fs::write(&path, Value::Array(replies.to_vec()).to_string()).unwrap();
        path
    }

    fn interactive(&self, replies: &Path, stdin: &str) -> Output {
        let mut child = self
            .command()
            .args(["chat", "--fixture"])
            .arg(replies)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

#[test]
fn agents_and_stop_slash_commands_are_wired_in_interactive_chat() {
    let fixture = Fixture::new("model:\n  default: parent-model\n");
    let replies = fixture.replies(&[json!({"reply":{"type":"text","chunks":["answer"]}})]);
    let output = fixture.interactive(
        &replies,
        "hello\n/agents\n/agents tail nope\n/agents steer nope focus\n/agents continue nope more\n/stop\n",
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("answer"), "{stdout}");
    assert!(stdout.contains("No live subagents"), "{stdout}");
    assert!(
        stdout.contains("No live transcript available for nope"),
        "{stdout}"
    );
    assert!(stdout.contains("No live subagent 'nope'"), "{stdout}");
    assert!(
        stdout.contains("No live background subagents to stop."),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("not supported by this port"), "{stderr}");
}

fn delegation_fixture(auto_approve: bool) -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/config.yaml"),
        format!(
            "model:\n  default: parent-model\ndelegation:\n  subagent_auto_approve: {auto_approve}\n"
        ),
    )
    .unwrap();
    let replies = root.join("replies.json");
    std::fs::write(
        &replies,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [{
                    "id": "d1", "name": "delegate_task",
                    "arguments": {"goal": "Write the inherited approval file"}
                }]}},
                {"reply": {"type": "text", "chunks": ["parent done"]}}
            ],
            "delegation": {"steps": [
                {"reply": {"type": "tool_calls", "calls": [{
                    "id": "w1", "name": "write_file",
                    "arguments": {"path": "auto.txt", "content": "approved"}
                }]}},
                {"reply": {"type": "text", "chunks": ["child finished"]}}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    (dir, home, replies)
}

#[test]
fn child_approval_inheritance_honors_subagent_auto_approve_in_cli() {
    {
        let (dir, home, replies) = delegation_fixture(true);
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", &home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .args(["chat", "-q", "delegate this", "--fixture"])
            .arg(&replies)
            .args([
                "--json",
                "--toolset",
                "delegation",
                "--toolset",
                "file",
                "--workspace",
            ])
            .arg(dir.path().join("workspace"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("workspace/auto.txt")).unwrap(),
            "approved"
        );
    }
    {
        let (dir, home, replies) = delegation_fixture(false);
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", &home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(dir.path().join("state"))
            .args(["chat", "-q", "delegate this", "--fixture"])
            .arg(&replies)
            .args([
                "--json",
                "--toolset",
                "delegation",
                "--toolset",
                "file",
                "--workspace",
            ])
            .arg(dir.path().join("workspace"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!dir.path().join("workspace/auto.txt").exists());
    }
}
