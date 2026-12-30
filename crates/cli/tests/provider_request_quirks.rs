#![forbid(unsafe_code)]

//! Provider request-time quirks through the CLI against loopback servers: DeepSeek thinking
//! extras, LM Studio's published reasoning options/probe cache, TokenHub effort defaults,
//! provider/user default headers, profile-declared Responses vocabularies and request tracing.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

struct Seen {
    method: String,
    path: String,
    headers: Vec<String>,
    body: Option<Value>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

struct Reply {
    content_type: &'static str,
    body: Value,
}

fn json_reply(body: Value) -> Reply {
    Reply {
        content_type: "application/json",
        body,
    }
}

fn completion(text: &str) -> Reply {
    json_reply(json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}]
    }))
}

/// Answer one connection per reply (HTTP 200) and return what each carried.
fn server(replies: Vec<Reply>) -> (SocketAddr, JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(20) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!(
                        "expected a provider request after {} received: {error}",
                        seen.len()
                    ),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().unwrap_or_default().to_owned();
            let headers: Vec<String> = lines.map(str::to_owned).collect();
            let body = (length > 0)
                .then(|| serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap());
            seen.push(Seen {
                method,
                path,
                headers,
                body,
            });
            let body = reply.body.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                reply.content_type,
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (address, task)
}

fn hermes(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_clear()
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "loopback-key")
        .arg("--state-dir")
        .arg(state);
    #[cfg(windows)]
    for name in ["SystemRoot", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn one_shot(state: &Path) -> Output {
    hermes(state).args(["chat", "-q", "Hi"]).output().unwrap()
}

fn write_config(state: &Path, config: &str) {
    std::fs::write(state.join("config.yaml"), config).unwrap();
}

#[test]
fn deepseek_v4_emits_thinking_and_clamps_effort_on_the_chat_wire() {
    let (address, task) = server(vec![completion("ok"), completion("off")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: deepseek\n  default: deepseek-v4-pro\n  base_url: http://{address}/v1\n  api_mode: chat_completions\nagent:\n  reasoning_effort: xhigh\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    write_config(
        state.path(),
        &format!(
            "model:\n  provider: deepseek\n  default: deepseek-v4-pro\n  base_url: http://{address}/v1\n  api_mode: chat_completions\nagent:\n  reasoning_effort: none\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert_eq!(
        seen[0].body.as_ref().unwrap()["thinking"],
        json!({"type": "enabled"})
    );
    assert_eq!(seen[0].body.as_ref().unwrap()["reasoning_effort"], "max");
    assert_eq!(
        seen[1].body.as_ref().unwrap()["thinking"],
        json!({"type": "disabled"})
    );
    assert!(
        seen[1]
            .body
            .as_ref()
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );
}

#[test]
fn lmstudio_probes_allowed_options_once_and_clamps_the_effort() {
    let models = json_reply(json!({
        "models": [{
            "key": "local-model",
            "capabilities": {"reasoning": {"allowed_options": ["off", "low", "high", "xhigh"]}}
        }]
    }));
    let (address, task) = server(vec![models, completion("first"), completion("second")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: lmstudio\n  default: local-model\n  base_url: http://{address}/api/v1\nagent:\n  reasoning_effort: max\n"
        ),
    );
    let mut child = hermes(state.path())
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
        .write_all(b"Hi\nAgain\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && !stderr.contains("Error:"),
        "{stderr}"
    );

    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].path, "/api/v1/models");
    assert_eq!(seen[1].method, "POST");
    assert_eq!(seen[1].path, "/v1/chat/completions");
    assert_eq!(seen[2].method, "POST");
    // max clamps to xhigh (published) and the probe result is cached for the second turn.
    assert_eq!(seen[1].body.as_ref().unwrap()["reasoning_effort"], "xhigh");
    assert_eq!(seen[2].body.as_ref().unwrap()["reasoning_effort"], "xhigh");
}

#[test]
fn tokenhub_defaults_to_high_and_omits_effort_when_thinking_is_off() {
    let (address, task) = server(vec![completion("ok"), completion("off")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: tencent-tokenhub\n  default: hy4-preview\n  base_url: http://{address}/v1\n  api_mode: chat_completions\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: tencent-tokenhub\n  default: hy4-preview\n  base_url: http://{address}/v1\n  api_mode: chat_completions\nagent:\n  reasoning_effort: none\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].body.as_ref().unwrap()["reasoning_effort"], "high");
    assert!(
        seen[1]
            .body
            .as_ref()
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );
}

#[test]
fn profile_default_headers_merge_with_user_default_headers() {
    let (address, task) = server(vec![completion("ok")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: openrouter\n  default: deepseek/deepseek-v4\n  base_url: http://{address}/v1\n  api_mode: chat_completions\n  default_headers:\n    X-Title: Custom Title\n    X-Team: blue\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].header("HTTP-Referer"),
        Some("https://hermes-agent.nousresearch.com")
    );
    assert_eq!(seen[0].header("X-Title"), Some("Custom Title"));
    assert_eq!(seen[0].header("X-User"), None);
    assert_eq!(seen[0].header("X-Team"), Some("blue"));
    assert_eq!(
        seen[0].header("X-OpenRouter-Categories"),
        Some("productivity,cli-agent")
    );
}

#[test]
fn custom_profile_declares_the_openai_compat_effort_vocabulary_on_responses() {
    let (address, task) = server(vec![json_reply(json!({
        "status": "completed",
        "output": [
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]}
        ]
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: custom\n  default: deepseek-flash\n  base_url: http://{address}/v1\n  api_mode: codex_responses\nagent:\n  reasoning_effort: max\n"
        ),
    );
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].body.as_ref().unwrap()["reasoning"]["effort"], "max");
    assert_eq!(
        seen[0].body.as_ref().unwrap()["include"],
        json!(["reasoning.encrypted_content"])
    );
}

#[test]
fn provider_default_max_tokens_apply_on_chat_completions() {
    let (address, task) = server(vec![completion("ok")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: kimi-coding\n  default: kimi-k3\n  base_url: http://{address}/v1\n  api_mode: chat_completions\n"
        ),
    );
    std::fs::write(state.path().join(".env"), "KIMI_API_KEY=loopback-key\n").unwrap();
    let output = one_shot(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert_eq!(seen[0].body.as_ref().unwrap()["max_tokens"], 32_000);
    assert!(seen[0].body.as_ref().unwrap().get("temperature").is_none());
}

#[test]
fn qwen_oauth_normalizes_message_parts_and_marks_system_cache_control() {
    let (address, task) = server(vec![completion("qwen ok")]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        "model:\n  provider: qwen-oauth\n  default: qwen3.7-plus\n  api_mode: chat_completions\n",
    );
    std::fs::write(
        state.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "qwen-oauth": {
                    "access_token": "qwen-token",
                    "label": "qwen"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut command = hermes(state.path());
    command
        .env("HERMES_QWEN_BASE_URL", format!("http://{address}/v1"))
        .args(["chat", "-q", "Hi"]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    let body = seen[0].body.as_ref().unwrap();
    assert_eq!(body["vl_high_resolution_images"], json!(true));
    let messages = body["messages"].as_array().unwrap();
    let system = messages
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap();
    let parts = system["content"].as_array().unwrap();
    assert_eq!(
        parts.last().unwrap()["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert!(parts.iter().all(|part| part["type"] == "text"));
    let user = messages
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap();
    assert!(user["content"].is_array());
}
