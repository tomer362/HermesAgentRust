#![forbid(unsafe_code)]
#![cfg(unix)]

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

    fn interactive(&self, arguments: Value, input: &str) -> Output {
        let fixture = self.root.join("interactive.json");
        std::fs::write(
            &fixture,
            json!([
                {"reply":{"type":"tool_calls","calls":[
                    {"id":"t","name":"execute_code","arguments":arguments}
                ]}},
                {"reply":{"type":"text","chunks":["done"]}}
            ])
            .to_string(),
        )
        .unwrap();
        let mut child = self
            .command()
            .args(["chat", "--fixture"])
            .arg(&fixture)
            .args([
                "--toolset",
                "code_execution",
                "--toolset",
                "file",
                "--workspace",
            ])
            .arg(&self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn run(&self, arguments: Value) -> Value {
        let fixture = self.root.join("replies.json");
        std::fs::write(
            &fixture,
            json!([
                {"reply":{"type":"tool_calls","calls":[
                    {"id":"t","name":"execute_code","arguments":arguments}
                ]}},
                {"reply":{"type":"text","chunks":["done"]}}
            ])
            .to_string(),
        )
        .unwrap();
        let output = self
            .command()
            .args(["chat", "-q", "go", "--fixture"])
            .arg(&fixture)
            .args([
                "--toolset",
                "code_execution",
                "--toolset",
                "file",
                "--workspace",
            ])
            .arg(&self.home)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out = String::from_utf8(output.stdout).unwrap();
        let committed: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        let transcript = self
            .command()
            .args(["transcript", committed["session_id"].as_str().unwrap()])
            .output()
            .unwrap();
        assert!(transcript.status.success());
        let messages: Vec<Value> = serde_json::from_slice(&transcript.stdout).unwrap();
        let result = messages.into_iter().find(|m| m["role"] == "tool").unwrap();
        serde_json::from_str(result["content"].as_str().unwrap()).unwrap()
    }
}

fn python_available() -> bool {
    ["python3", "python"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

#[test]
fn approved_execute_code_runs_python_in_the_workspace() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("approvals: {single_query_mode: approve}\n");
    let result = fixture.run(json!({
        "code": "import os\nopen('made.txt', 'w').write('ok')\nprint('hello', os.getcwd().endswith('home'))"
    }));
    assert_eq!(result["status"], "success", "{result}");
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(
        result["output"].as_str().unwrap().contains("hello True"),
        "{result}"
    );
    assert_eq!(result["tool_calls_made"], 0);
    assert_eq!(result["kernel"]["mode"], "session");
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("made.txt")).unwrap(),
        "ok"
    );
}

#[test]
fn refused_or_invalid_calls_do_not_run_or_prompt() {
    if !python_available() {
        return;
    }
    // Default single_query_mode is deny, so a valid script is refused before running.
    let fixture = Fixture::new("{}\n");
    let result = fixture.run(json!({"code": "open('blocked.txt', 'w').write('no')"}));
    assert!(result.get("error").is_some(), "{result}");
    assert!(!fixture.home.join("blocked.txt").exists());

    // Misdirected shell arguments return the terminal-redirect error, not an approval error.
    let result = fixture.run(json!({"command": "touch skipped"}));
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Use terminal(command=...)"),
        "{result}"
    );
    assert!(!fixture.home.join("skipped").exists());
}

#[test]
fn configured_timeout_kills_the_kernel_and_reports_state_loss() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new(
        "approvals: {single_query_mode: approve}\ncode_execution:\n  timeout: 1\n  mode: strict\n",
    );
    let result = fixture.run(json!({"code": "import time\ntime.sleep(10)"}));
    assert_eq!(result["status"], "timeout", "{result}");
    assert_eq!(result["exit_code"], -1, "{result}");
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("timed out after 1s"), "{result}");
    assert!(error.contains("state was lost"), "{result}");
    assert!(
        result["output"].as_str().unwrap().contains("⏰"),
        "{result}"
    );
}

#[test]
fn rpc_tool_errors_and_tool_calls_are_reported_in_the_cli_envelope() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new(
        "approvals: {single_query_mode: approve}\ncode_execution:\n  timeout: 10\n  max_tool_calls: 2\n",
    );
    let code = r#"
from hermes_tools import read_file, write_file
write_file("note.txt", "hello\n")
print(read_file("note.txt")["content"].strip())
"#;
    let result = fixture.run(json!({"code": code}));
    assert_eq!(result["status"], "success", "{result}");
    assert!(
        result["output"].as_str().unwrap().contains("hello"),
        "{result}"
    );
    assert_eq!(result["tool_calls_made"], 2, "{result}");
    let _ = Path::new(&fixture.home);
}

#[test]
fn interactive_cli_prompts_for_the_whole_script() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("{}\n");
    let code = "open('from_prompt.txt', 'w').write('ok')\nprint('ran')";
    // Deny: the script never runs and the prompt showed the redacted script preview.
    let denied = fixture.interactive(json!({"code": code}), "go\nd\n");
    assert!(denied.status.success());
    let stdout = String::from_utf8_lossy(&denied.stdout);
    assert!(stdout.contains("execute_code script execution"), "{stdout}");
    assert!(stdout.contains("open('from_prompt.txt'"), "{stdout}");
    assert!(!fixture.home.join("from_prompt.txt").exists());

    // Once: the script runs after the interactive choice.
    let fixture = Fixture::new("{}\n");
    let allowed = fixture.interactive(json!({"code": code}), "go\no\n");
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert!(fixture.home.join("from_prompt.txt").exists());
}
