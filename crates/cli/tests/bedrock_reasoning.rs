#![forbid(unsafe_code)]

//! Bedrock Converse reasoning controls and redacted-reasoning rejection
//! recovery through the CLI against a loopback Converse server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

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
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    serde_json::from_slice(&request).unwrap()
}

fn write_response(socket: &mut std::net::TcpStream, status: &str, body: &Value) {
    let body = body.to_string();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn hermes(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_remove("AWS_ACCESS_KEY_ID")
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-api-key")
        .arg("--state-dir")
        .arg(home);
    command
}

#[test]
fn bedrock_converse_request_carries_thinking_and_streams_reasoning_event() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = read_request(&socket);
        write_response(
            &mut socket,
            "200 OK",
            &json!({
                "output": {"message": {"role": "assistant", "content": [
                    {"reasoningContent": {"reasoningText": {"text": "plan", "signature": "SIG"}}},
                    {"text": "Answer."}
                ]}},
                "stopReason": "end_turn",
                "usage": {"inputTokens": 4, "outputTokens": 2}
            }),
        );
        request
    });
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        format!(
            "model:\n  provider: bedrock\n  default: us.anthropic.claude-opus-4-8-v1:0\n  base_url: {base}\n  region: us-east-1\nagent:\n  reasoning_effort: high\n"
        ),
    )
    .unwrap();
    let output = hermes(home.path())
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let reasoning: String = events
        .iter()
        .filter(|event| event["type"] == "reasoning")
        .map(|event| event["delta"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(reasoning, "plan");
    assert_eq!(
        events
            .iter()
            .find(|event| event["type"] == "committed")
            .unwrap()["response"],
        "Answer."
    );
    let request = server.join().unwrap();
    assert_eq!(
        request["additionalModelRequestFields"],
        json!({
            "thinking": {"type": "adaptive", "display": "summarized"},
            "output_config": {"effort": "high"}
        })
    );
}

#[test]
fn bedrock_redacted_reasoning_rejection_strips_and_retries_once() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            match turn {
                0 => write_response(
                    &mut socket,
                    "200 OK",
                    &json!({
                        "output": {"message": {"role": "assistant", "content": [
                            {"reasoningContent": {"redactedContent": "U0VDUkVU"}},
                            {"text": "Checking."},
                            {"toolUse": {"toolUseId": "toolu_1", "name": "fixture_echo",
                                         "input": {"text": "Echo result"}}}
                        ]}},
                        "stopReason": "tool_use",
                        "usage": {"inputTokens": 5, "outputTokens": 4}
                    }),
                ),
                1 => write_response(
                    &mut socket,
                    "400 Bad Request",
                    &json!({"message": "ValidationException: invalid encryption for redacted content"}),
                ),
                _ => write_response(
                    &mut socket,
                    "200 OK",
                    &json!({
                        "output": {"message": {"role": "assistant", "content": [{"text": "Recovered."}]}},
                        "stopReason": "end_turn",
                        "usage": {"inputTokens": 5, "outputTokens": 2}
                    }),
                ),
            }
        }
        seen
    });
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        format!(
            "model:\n  provider: bedrock\n  default: us.anthropic.claude-opus-4-8-v1:0\n  base_url: {base}\n  region: us-east-1\n"
        ),
    )
    .unwrap();
    let output = hermes(home.path())
        .args(["chat", "-q", "Hi", "--fixture-tools", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert_eq!(
        events
            .iter()
            .find(|event| event["type"] == "committed")
            .unwrap()["response"],
        "Recovered."
    );
    let seen = server.join().unwrap();
    assert!(seen[1].to_string().contains("redactedContent"));
    assert!(!seen[2].to_string().contains("redactedContent"));
    assert!(seen[2].to_string().contains("toolUse"));
}
