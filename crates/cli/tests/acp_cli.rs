#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

fn hermes_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_remove("HERMES_YOLO_MODE");
    command
}

fn cli(state: &Path, profile: &str, arguments: &[&str]) -> Output {
    hermes_command()
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn seed(state: &Path, profile: &str) -> PathBuf {
    let dir = state.join("profiles").join(profile);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), "{}\n").unwrap();
    dir
}

struct ChildAcp {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<String>,
    stderr_path: PathBuf,
}

impl ChildAcp {
    fn spawn(state: &Path, profile: &str) -> Self {
        let stderr_path = state.join("acp.stderr");
        let stderr = std::fs::File::create(&stderr_path).unwrap();
        let mut child = hermes_command()
            .arg("--state-dir")
            .arg(state)
            .arg("--profile")
            .arg(profile)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr))
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            stderr_path,
        }
    }

    fn send(&mut self, frame: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin
            .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
            .unwrap();
        stdin.flush().unwrap();
    }

    fn read_line(&mut self) -> String {
        self.rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for ACP stderr/stdout line")
    }

    fn read_frame(&mut self) -> Value {
        let line = self.read_line();
        serde_json::from_str(line.trim())
            .unwrap_or_else(|error| panic!("server wrote non-JSON to stdout: {error}: {line:?}"))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let mut seen = Vec::new();
        loop {
            let frame = self.read_frame();
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return (frame, seen);
            }
            seen.push(frame);
        }
    }

    fn finish(mut self) -> Output {
        drop(self.stdin.take());
        let Self {
            mut child,
            rx,
            stderr_path,
            ..
        } = self;
        let (tx, status_rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(child.wait());
        });
        let status = status_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("ACP server did not exit after stdin EOF")
            .unwrap();
        // Drain any remaining stdout lines so the reader thread exits before the test ends.
        while rx.try_recv().is_ok() {}
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        Output {
            status,
            stdout: Vec::new(),
            stderr: stderr.into_bytes(),
        }
    }
}

#[test]
fn acp_version_check_setup_and_setup_browser_surfaces() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "coder");

    let version = cli(&state, "coder", &["acp", "--version"]);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let check = cli(&state, "coder", &["acp", "--check"]);
    assert!(check.status.success());
    assert!(String::from_utf8_lossy(&check.stdout).contains("Hermes ACP check OK"));

    let setup = cli(&state, "coder", &["acp", "--setup"]);
    assert!(setup.status.success());
    assert!(
        String::from_utf8_lossy(&setup.stdout).contains("hermes model"),
        "{}",
        String::from_utf8_lossy(&setup.stdout)
    );

    let setup_browser = cli(&state, "coder", &["acp", "--setup-browser"]);
    assert!(!setup_browser.status.success());
    assert!(
        String::from_utf8_lossy(&setup_browser.stderr).contains("not supported by this port yet")
    );
}

#[test]
fn acp_stdio_entry_logs_startup_security_posture_to_agent_log() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile_dir = seed(&state, "coder");
    std::fs::write(
        profile_dir.join("config.yaml"),
        "model:\n  default: safe-model\nplatforms:\n  api_server:\n    enabled: true\n    extra:\n      host: 0.0.0.0\n",
    )
    .unwrap();
    let mut child = ChildAcp::spawn(&state, "coder");
    let (init, _) = child.request(
        1,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "fake-editor", "version": "1.0"},
        }),
    );
    assert!(init.get("error").is_none(), "{init}");
    let output = child.finish();
    assert!(output.status.success(), "{:?}", output.status);
    let log = std::fs::read_to_string(profile_dir.join("logs/agent.log")).unwrap();
    assert!(
        log.contains("WARNING security: Security posture audit found"),
        "{log}"
    );
    assert!(log.contains("NO API_SERVER_KEY"), "{log}");
}

#[test]
fn acp_stdio_entry_serves_initialize_sessions_and_clean_shutdown() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile_dir = seed(&state, "coder");
    let mut child = ChildAcp::spawn(&state, "coder");

    let (init, _) = child.request(
        1,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": true, "writeTextFile": true}},
            "clientInfo": {"name": "fake-editor", "version": "1.0"},
        }),
    );
    assert!(init.get("error").is_none(), "{init}");
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["agentInfo"]["name"], "hermes-agent");
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    assert!(
        init["result"]["authMethods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|method| method["id"] == "hermes-setup" && method["type"] == "terminal")
    );

    let (created, _) = child.request(
        2,
        "session/new",
        json!({"cwd": profile_dir.to_string_lossy(), "mcpServers": []}),
    );
    assert!(created.get("error").is_none(), "{created}");
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
    assert!(!session_id.is_empty());
    assert_eq!(created["result"]["modes"]["currentModeId"], "default");
    let option_ids: Vec<&str> = created["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|option| option["id"].as_str())
        .collect();
    assert!(option_ids.contains(&"edit_approval_policy"));
    assert!(option_ids.contains(&"reasoning_effort"));

    let (unknown_session, _) = child.request(
        3,
        "session/prompt",
        json!({"sessionId": "nonexistent", "prompt": [{"type": "text", "text": "hi"}]}),
    );
    assert_eq!(unknown_session["result"]["stopReason"], "refusal");

    let (unknown_method, _) = child.request(4, "bogus/method", json!({}));
    assert_eq!(unknown_method["error"]["code"], -32601);

    child.send(&json!({"jsonrpc": "2.0", "id": 5, "method": "session/list", "params": {"cwd": profile_dir.to_string_lossy()}}));
    let listed = loop {
        let frame = child.read_frame();
        if frame.get("id").and_then(Value::as_u64) == Some(5) {
            break frame;
        }
    };
    assert!(listed["result"]["sessions"].is_array());

    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(b"not-json\n").unwrap();
    stdin.flush().unwrap();
    let parse_error = loop {
        let frame = child.read_frame();
        if frame.get("id").is_some_and(Value::is_null) && frame.get("error").is_some() {
            break frame;
        }
    };
    assert_eq!(parse_error["error"]["code"], -32700);

    let output = child.finish();
    assert!(output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Starting hermes-agent ACP adapter"),
        "{stderr}"
    );
}
