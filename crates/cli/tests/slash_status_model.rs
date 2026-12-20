#![forbid(unsafe_code)]

//! Interactive `/status`, `/model <name>` and `/approvals <mode>`, driven through piped stdin.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

fn profile(config: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    std::fs::write(dir.path().join("state/config.yaml"), config).unwrap();
    dir
}

fn chat(root: &Path, stdin: &str) -> Output {
    let replies = root.join("replies.json");
    std::fs::write(
        &replies,
        json!([{"reply":{"type":"text","chunks":["ok"]}}]).to_string(),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HOME", root)
        .arg("--state-dir")
        .arg(root.join("state"))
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

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn config(dir: &TempDir) -> String {
    std::fs::read_to_string(dir.path().join("state/config.yaml")).unwrap()
}

#[test]
fn approvals_mode_is_persisted_into_an_existing_block() {
    let dir = profile("# keep\napprovals:\n  timeout: 30\n  mode: manual\nother: 1\n");
    let output = chat(dir.path(), "/approvals off\n/approvals\n");
    let text = out(&output);
    assert_eq!(
        text.matches("  Approval mode: off (persistent profile setting).")
            .count(),
        2,
        "{text}"
    );
    assert_eq!(
        config(&dir),
        "# keep\napprovals:\n  timeout: 30\n  mode: off\nother: 1\n"
    );
}

#[test]
fn approvals_mode_is_added_when_the_key_or_block_is_missing() {
    let dir = profile("approvals:\n  timeout: 30\n");
    chat(dir.path(), "/approvals smart\n");
    assert_eq!(config(&dir), "approvals:\n  mode: smart\n  timeout: 30\n");

    let dir = profile("model: {default: x}\n");
    chat(dir.path(), "/APPROVALS Manual\n");
    assert_eq!(
        config(&dir),
        "model: {default: x}\napprovals:\n  mode: manual\n"
    );

    let dir = profile("approvals: {timeout: 30, mode: off}\n");
    chat(dir.path(), "/approvals manual\n");
    assert_eq!(config(&dir), "approvals: {timeout: 30, mode: manual}\n");
}

#[test]
fn approvals_rejects_unknown_modes_and_unsafe_config_shapes() {
    let dir = profile("approvals: [a]\n");
    let output = chat(dir.path(), "/approvals bogus\n/approvals off\n");
    let text = out(&output);
    assert!(
        text.contains("  Usage: /approvals [manual|smart|off]"),
        "{text}"
    );
    assert!(text.contains("  Failed to save approval mode:"), "{text}");
    assert_eq!(config(&dir), "approvals: [a]\n");
}

#[test]
fn status_reports_session_model_and_approvals() {
    let dir = profile("approvals:\n  mode: manual\n");
    let output = chat(dir.path(), "/title Release check\n/status\n");
    let text = out(&output);
    assert!(text.contains("Hermes CLI Status"), "{text}");
    assert!(text.contains("Session ID: "), "{text}");
    assert!(text.contains("Path: "), "{text}");
    assert!(text.contains("Model: (unknown) (unknown)"), "{text}");
    assert!(text.contains("Approvals: manual"), "{text}");
    assert!(text.contains("Tokens: 0"), "{text}");
    assert!(text.contains("Agent Running: No"), "{text}");
    assert!(text.contains("Created: 20"), "{text}");
}

#[test]
fn model_switching_needs_a_real_model_and_rejects_unported_flags() {
    let dir = profile("{}\n");
    let output = chat(
        dir.path(),
        "/model gpt-x\n/model --refresh\n/model gpt-x extra\n/model gpt-x --once --global\n/model reset --global\n/model gpt-x --reasoning turbo\n",
    );
    let text = out(&output);
    assert!(
        text.contains("The scripted fixture model cannot be switched."),
        "{text}"
    );
    assert!(
        text.contains("Cleared model picker cache. Refreshing..."),
        "{text}"
    );
    assert!(
        text.contains("Usage: /model <name> [--provider <slug>]"),
        "{text}"
    );
    assert!(
        text.contains("/model --once cannot be combined with --global"),
        "{text}"
    );
    assert!(text.contains("/model reset takes no flags"), "{text}");
    assert!(
        text.contains(
            "/model --reasoning takes none, minimal, low, medium, high, xhigh, max or ultra."
        ),
        "{text}"
    );
}

fn read_request(socket: &std::net::TcpStream) -> Value {
    let mut reader = BufReader::new(socket);
    let headers: Vec<_> = (&mut reader)
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    let length = headers
        .iter()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn model_switch_applies_to_later_requests_and_status() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let dir = profile(&format!(
        "model: {{default: first-model, base_url: '{base}'}}\n"
    ));
    let server = thread::spawn(move || {
        let started = Instant::now();
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(20) =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("expected model switch request: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let request = read_request(&socket);
        let body = json!({
            "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })
        .to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        request
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut child = command
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "loopback-key")
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .args(["chat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/model second-model\nhello\n/status\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && !stderr.contains("Error:"),
        "{stderr}"
    );
    let request = server.join().unwrap();
    assert_eq!(request["model"], "second-model");
    let text = out(&output);
    assert!(
        text.contains("  \u{2713} Model switched: second-model"),
        "{text}"
    );
    assert!(text.contains("    (session only"), "{text}");
    assert!(text.contains("Model: second-model (unknown)"), "{text}");
    assert!(text.contains("Tokens: 15"), "{text}");
}
