#![forbid(unsafe_code)]

//! Configured MCP servers must reach the model from every kind of session. Each test runs the
//! real binary against a loopback model and the fake stdio MCP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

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

fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Answer one chat completion per reply and hand back each request body.
fn model_server(replies: Vec<Value>) -> (SocketAddr, Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let body: Value = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "request ended early");
                bytes.extend_from_slice(&chunk[..count]);
                let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if bytes.len() >= end + 4 + length {
                    break serde_json::from_slice(&bytes[end + 4..]).unwrap();
                }
            };
            sender.send(body).unwrap();
            let reply = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    (address, receiver)
}

fn text(content: &str) -> Value {
    json!({"choices": [{"finish_reason": "stop",
        "message": {"role": "assistant", "content": content}}]})
}

fn tool_call(name: &str, arguments: Value) -> Value {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {
        "role": "assistant", "content": null,
        "tool_calls": [{"id": format!("call-{name}"), "type": "function", "function": {
            "name": name, "arguments": arguments.to_string()}}]}}]})
}

fn echo() -> Value {
    tool_call("mcp__fake__echo", json!({"text": "over mcp"}))
}

/// Write a profile whose model is `address` and which configures the `fake` MCP server.
fn configure(
    root: &Path,
    address: SocketAddr,
    python: &Path,
    server_extra: &str,
    tail: &str,
) -> PathBuf {
    let trace = root.join("mcp-trace.jsonl");
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "timezone: UTC\nmodel:\n  default: m\n  base_url: http://{address}/v1\nmcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_TRACE: {}\n{server_extra}{tail}",
            json!(python),
            json!(script),
            json!(trace),
        ),
    )
    .unwrap();
    trace
}

fn hermes(root: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(root)
        .args(arguments)
        .output()
        .unwrap()
}

fn interactive_hermes(root: &Path, input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(root)
        .arg("chat")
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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn next(requests: &Receiver<Value>) -> Value {
    requests
        .recv_timeout(Duration::from_secs(30))
        .expect("model request")
}

fn offered(request: &Value) -> Vec<&str> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn last_message(request: &Value) -> &str {
    request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
}

fn method_count(trace: &Path, method: &str) -> usize {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == method)
        .count()
}

#[test]
fn one_shot_chat_calls_an_mcp_tool_and_survives_a_broken_server() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![echo(), text("done")]);
    configure(
        root.path(),
        address,
        &python,
        "",
        "  broken:\n    command: /nonexistent/hermes-mcp-server\n",
    );
    let output = hermes(root.path(), &["chat", "-q", "hi"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(offered(&next(&requests)).contains(&"mcp__fake__echo"));
    assert!(last_message(&next(&requests)).contains("over mcp"));
    assert_eq!(
        stderr(&output)
            .matches("MCP server 'broken' is unavailable")
            .count(),
        1,
        "{}",
        stderr(&output)
    );
}

#[test]
fn sampling_route_uses_main_model_tool_use_and_returns_it_to_the_server() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![
        tool_call("mcp__fake__sample", json!({})),
        json!({"choices": [{"finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": null,
            "tool_calls": [{"id": "call-weather", "type": "function", "function": {
                "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]}}]}),
        text("done"),
    ]);
    let trace = configure(
        root.path(),
        address,
        &python,
        "      FAKE_MCP_MODE: interactive\n      FAKE_MCP_SAMPLE_TOOLS: \"1\"\n",
        "",
    );
    let output = hermes(root.path(), &["chat", "-q", "hi"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        offered(&next(&requests)).contains(&"mcp__fake__sample"),
        "sample tool was not offered"
    );
    let sampling = next(&requests);
    assert_eq!(sampling["model"], json!("fake-model"), "{sampling}");
    assert_eq!(sampling["max_tokens"], json!(50), "{sampling}");
    assert!(
        sampling["messages"].to_string().contains("be nice"),
        "{sampling}"
    );
    assert!(
        sampling["messages"]
            .to_string()
            .contains("hello <b>world</b>"),
        "{sampling}"
    );
    assert_eq!(
        sampling["tools"][0]["function"]["name"],
        json!("get_weather"),
        "{sampling}"
    );
    let final_request = next(&requests);
    let tool_result = last_message(&final_request);
    assert!(
        tool_result.contains("sampled:assistant:fake-model:"),
        "{tool_result}"
    );
    assert!(tool_result.contains("tool_use"), "{tool_result}");
    assert!(tool_result.contains("get_weather"), "{tool_result}");
    assert!(tool_result.contains("Paris"), "{tool_result}");
    assert_eq!(method_count(&trace, "tools/call"), 1);
}

#[test]
fn interactive_elicitation_prompts_on_stdin_and_redacts_the_server_message() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![
        tool_call("mcp__fake__elicit", json!({})),
        text("done"),
    ]);
    let trace = configure(
        root.path(),
        address,
        &python,
        "      FAKE_MCP_MODE: interactive\n",
        "",
    );
    let output = interactive_hermes(root.path(), "go\nYes\n");
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Approve access"), "{stdout}");
    assert!(stdout.contains("Yes"), "{stdout}");
    assert!(!stdout.contains("secret-value"), "{stdout}");
    next(&requests);
    let after = next(&requests);
    let tool_result = last_message(&after);
    assert!(tool_result.contains("elicited:accept"), "{tool_result}");
    assert!(tool_result.contains("approved"), "{tool_result}");
    assert_eq!(method_count(&trace, "tools/call"), 1);
}

#[test]
fn untrusted_servers_cannot_run_write_tools() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) =
        model_server(vec![tool_call("mcp__fake__env", json!({})), text("done")]);
    let trace = configure(root.path(), address, &python, "    trust: untrusted\n", "");
    let output = hermes(root.path(), &["chat", "-q", "hi"]);
    next(&requests);
    assert_eq!(method_count(&trace, "tools/call"), 0, "{}", stderr(&output));
    assert_eq!(method_count(&trace, "tools/list"), 1);
}

#[test]
fn explicit_toolsets_admit_only_named_servers() {
    let Some(python) = python() else { return };
    for (arguments, expected) in [
        (vec!["--toolset", "todo"], false),
        (vec!["--toolset", "todo", "--toolset", "mcp-fake"], true),
    ] {
        let root = tempdir().unwrap();
        let (address, requests) = model_server(vec![text("done")]);
        let trace = configure(root.path(), address, &python, "", "");
        let mut command = vec!["chat", "-q", "hi"];
        command.extend(&arguments);
        let output = hermes(root.path(), &command);
        assert!(output.status.success(), "{}", stderr(&output));
        let request = next(&requests);
        assert_eq!(
            offered(&request).contains(&"mcp__fake__echo"),
            expected,
            "{arguments:?}"
        );
        assert_eq!(method_count(&trace, "initialize"), usize::from(expected));
    }

    let root = tempdir().unwrap();
    let (address, _requests) = model_server(Vec::new());
    configure(root.path(), address, &python, "", "");
    let output = hermes(
        root.path(),
        &["chat", "-q", "hi", "--toolset", "mcp-missing"],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("no such server in mcp_servers"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn delegated_children_share_the_parents_servers() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![
        tool_call("delegate_task", json!({"goal": "echo something"})),
        echo(),
        text("child done"),
        text("parent done"),
    ]);
    let trace = configure(root.path(), address, &python, "", "");
    let output = hermes(
        root.path(),
        &[
            "chat",
            "-q",
            "hi",
            "--toolset",
            "delegation",
            "--toolset",
            "mcp-fake",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    next(&requests);
    let child = next(&requests);
    assert!(
        offered(&child).contains(&"mcp__fake__echo"),
        "{:?}",
        offered(&child)
    );
    assert!(last_message(&next(&requests)).contains("over mcp"));
    assert_eq!(method_count(&trace, "initialize"), 1);
}

#[tokio::test]
async fn gateway_turns_share_one_connection() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![echo(), text("one"), echo(), text("two")]);
    let trace = configure(root.path(), address, &python, "", "");
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .arg("--state-dir")
        .arg(root.path())
        .arg("gateway")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut gateway = ChildGuard(command.spawn().unwrap());
    let mut line = String::new();
    BufReader::new(gateway.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let base = line[line.find("http://").expect("gateway address")..]
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for expected in ["one", "two"] {
        let response: Value = client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(KEY)
            .json(&json!({"messages": [{"role": "user", "content": expected}]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            response["choices"][0]["message"]["content"], expected,
            "{response}"
        );
        assert!(offered(&next(&requests)).contains(&"mcp__fake__echo"));
        assert!(last_message(&next(&requests)).contains("over mcp"));
    }
    assert_eq!(method_count(&trace, "initialize"), 1);
    assert_eq!(method_count(&trace, "tools/call"), 2);
}

#[test]
fn cron_jobs_call_mcp_tools_and_honor_their_allowlist() {
    let Some(python) = python() else { return };
    for (toolsets, expected) in [
        (Value::Null, true),
        (json!(["todo"]), true),
        (json!(["todo", "mcp-fake"]), true),
        (json!(["todo", "no_mcp"]), false),
        (json!([]), false),
    ] {
        let root = tempdir().unwrap();
        let replies = if expected {
            vec![echo(), text("done")]
        } else {
            vec![text("done")]
        };
        let (address, requests) = model_server(replies);
        configure(root.path(), address, &python, "", "");
        std::fs::create_dir_all(root.path().join("cron")).unwrap();
        let mut job = json!({
            "id": "j", "name": "j", "prompt": "hi", "enabled": true, "state": "scheduled",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        if !toolsets.is_null() {
            job["enabled_toolsets"] = toolsets.clone();
        }
        std::fs::write(
            root.path().join("cron/jobs.json"),
            json!({"jobs": [job]}).to_string(),
        )
        .unwrap();
        let output = hermes(
            root.path(),
            &[
                "cron",
                "daemon",
                "--enable-scheduler-daemon",
                "--confirm-python-scheduler-stopped",
                "--now",
                "2030-01-01T10:00:00Z",
                "--interval-seconds",
                "60",
                "--max-iterations",
                "1",
            ],
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            stdout.contains("j: response: done"),
            "{toolsets}: {stdout}{}",
            stderr(&output)
        );
        let first = next(&requests);
        assert_eq!(
            offered(&first).contains(&"mcp__fake__echo"),
            expected,
            "{toolsets}"
        );
        if expected {
            assert!(last_message(&next(&requests)).contains("over mcp"));
        }
    }
}

#[test]
fn one_off_cron_tick_merges_mcp_tools_and_honors_cron_toolset_gate() {
    let Some(python) = python() else { return };
    for (tail, expected) in [
        ("", true),
        ("platform_toolsets:\n  cron: [mcp-fake]\n", true),
        ("platform_toolsets:\n  cron: [no_mcp]\n", false),
        ("platform_toolsets:\n  cron: []\n", false),
    ] {
        let root = tempdir().unwrap();
        let replies = if expected {
            vec![echo(), text("done")]
        } else {
            vec![text("done")]
        };
        let (address, requests) = model_server(replies);
        let trace = configure(root.path(), address, &python, "", tail);
        std::fs::create_dir_all(root.path().join("cron")).unwrap();
        let job = json!({
            "id": "j",
            "name": "j",
            "prompt": "hi",
            "enabled": true,
            "state": "scheduled",
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": "2030-01-01T10:00:00+00:00"
        });
        std::fs::write(
            root.path().join("cron/jobs.json"),
            json!({"jobs": [job]}).to_string(),
        )
        .unwrap();
        let output = hermes(
            root.path(),
            &[
                "cron",
                "tick",
                "--enable-scheduler-tick",
                "--confirm-python-scheduler-stopped",
                "--now",
                "2030-01-01T10:00:00Z",
            ],
        );
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success() && stdout.contains("j: response: done"),
            "{tail:?}: {stdout}{}",
            stderr(&output)
        );
        let first = next(&requests);
        assert_eq!(
            offered(&first).contains(&"mcp__fake__echo"),
            expected,
            "{tail:?} offered {:?}",
            offered(&first)
        );
        if expected {
            assert!(last_message(&next(&requests)).contains("over mcp"));
        }
        assert_eq!(
            method_count(&trace, "initialize"),
            usize::from(expected),
            "{tail:?}"
        );
    }
}

#[test]
fn interactive_chat_refreshes_mcp_tool_definitions_after_list_changed() {
    let Some(python) = python() else { return };
    let root = tempdir().unwrap();
    let (address, requests) = model_server(vec![
        tool_call("mcp__fake__trigger", json!({})),
        text("first done"),
        text("second done"),
    ]);
    let trace = configure(
        root.path(),
        address,
        &python,
        "      FAKE_MCP_MODE: dynamic\n",
        "",
    );
    let output = interactive_hermes(root.path(), "first\nsecond\n");
    assert!(output.status.success(), "{}", stderr(&output));
    let first = next(&requests);
    assert!(
        offered(&first).contains(&"mcp__fake__trigger"),
        "{:?}",
        offered(&first)
    );
    assert!(!offered(&first).contains(&"mcp__fake__dynamic_tool"));
    assert!(last_message(&next(&requests)).contains("triggered:1"));
    let second_turn = next(&requests);
    assert!(
        offered(&second_turn).contains(&"mcp__fake__dynamic_tool"),
        "{:?}",
        offered(&second_turn)
    );
    assert_eq!(method_count(&trace, "initialize"), 1);
}
