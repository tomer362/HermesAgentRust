#![forbid(unsafe_code)]

//! Anthropic extended thinking against loopback servers: the request's thinking fields per
//! profile effort and model, buffered and streamed `thinking`/`redacted_thinking` parsing,
//! replay of signed blocks in the tool loop and after a resume, and the runaway watch on
//! thinking deltas.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// A loopback base whose URL contains `anthropic.com`, so the replay policy treats it as the
/// native route (thinking is kept and signed blocks are preserved).
fn native_base(listener: &TcpListener) -> String {
    format!("http://{}/anthropic.com/v1", listener.local_addr().unwrap())
}

fn read_request(socket: &std::net::TcpStream) -> (Vec<String>, Value) {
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
    (headers, serde_json::from_slice(&request).unwrap())
}

/// The SSE frames of one Messages reply built from its content blocks.
fn frames(stop: &str, content: &[Value]) -> Vec<Value> {
    let mut out = vec![json!({"type": "message_start", "message": {
        "role": "assistant", "usage": {"input_tokens": 12, "output_tokens": 1}
    }})];
    for (index, block) in content.iter().enumerate() {
        let delta =
            |delta: Value| json!({"type": "content_block_delta", "index": index, "delta": delta});
        match block["type"].as_str().unwrap() {
            "thinking" => {
                out.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "thinking", "thinking": ""}}));
                out.push(delta(
                    json!({"type": "thinking_delta", "thinking": block["thinking"]}),
                ));
                if let Some(signature) = block.get("signature") {
                    out.push(delta(
                        json!({"type": "signature_delta", "signature": signature}),
                    ));
                }
            }
            "text" => {
                out.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "text", "text": ""}}));
                out.push(delta(json!({"type": "text_delta", "text": block["text"]})));
            }
            "tool_use" => {
                out.push(json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "tool_use", "id": block["id"],
                                      "name": block["name"], "input": {}}}));
                out.push(delta(json!({"type": "input_json_delta",
                    "partial_json": block["input"].to_string()})));
            }
            _ => out.push(
                json!({"type": "content_block_start", "index": index, "content_block": block}),
            ),
        }
        out.push(json!({"type": "content_block_stop", "index": index}));
    }
    out.push(
        json!({"type": "message_delta", "delta": {"stop_reason": stop},
        "usage": {"output_tokens": 40}}),
    );
    out.push(json!({"type": "message_stop"}));
    out
}

/// One scripted `(stop_reason, content blocks)` reply per request; returns the headers and
/// bodies it saw.
fn serve(
    listener: TcpListener,
    replies: Vec<(&'static str, Vec<Value>)>,
    stream: bool,
) -> thread::JoinHandle<Vec<(Vec<String>, Value)>> {
    thread::spawn(move || {
        let mut seen = Vec::new();
        for (stop, content) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            if stream {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for frame in frames(stop, &content) {
                    write!(socket, "data: {frame}\n\n").unwrap();
                }
            } else {
                let body = json!({"role": "assistant", "stop_reason": stop, "content": content,
                    "usage": {"input_tokens": 12, "output_tokens": 40}})
                .to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        seen
    })
}

fn chat(
    home: &Path,
    base: &str,
    model: &str,
    query: &str,
    resume: Option<&str>,
    stream: bool,
) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_ANTHROPIC_MESSAGES_API_KEY", "test-only-key")
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", query]);
    if let Some(id) = resume {
        command.args(["--resume", id]);
    }
    command.args(["--model", model, "--base-url", base]);
    command.args([
        "--api-mode",
        "anthropic_messages",
        "--fixture-tools",
        "--json",
    ]);
    if stream {
        command.arg("--stream");
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn text(content: &str) -> Value {
    json!({"type": "text", "text": content})
}

fn first_request(config: &str, model: &str) -> (Vec<String>, Value) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server = serve(listener, vec![("end_turn", vec![text("ok")])], false);
    chat(home.path(), &base, model, "Hi", None, false);
    server.join().unwrap().remove(0)
}

#[test]
fn request_thinking_fields_follow_profile_effort_and_model() {
    let betas = |headers: &[String]| -> String {
        let mut joined = String::new();
        for line in headers {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("anthropic-beta")
            {
                if !joined.is_empty() {
                    joined.push(',');
                }
                joined.push_str(value.trim());
            }
        }
        joined
    };
    let beta =
        |headers: &[String], value: &str| betas(headers).split(',').any(|item| item == value);
    // Adaptive models: effort rides output_config, display is summarized.
    let (headers, body) = first_request("agent:\n  reasoning_effort: high\n", "claude-opus-4-7");
    assert_eq!(
        body["thinking"],
        json!({"type": "adaptive", "display": "summarized"})
    );
    assert_eq!(body["output_config"], json!({"effort": "high"}));
    assert!(body.get("temperature").is_none());
    assert!(beta(&headers, "interleaved-thinking-2025-05-14"));
    assert!(beta(&headers, "fine-grained-tool-streaming-2025-05-14"));
    // xhigh downgrades to max on the 4.6 family.
    let (_, body) = first_request("agent:\n  reasoning_effort: xhigh\n", "claude-sonnet-4-6");
    assert_eq!(body["output_config"], json!({"effort": "max"}));
    // Legacy manual budget: temperature 1 and room for the budget on top of the answer.
    let (_, body) = first_request("agent:\n  reasoning_effort: high\n", "claude-3-7-sonnet");
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "budget_tokens": 16000})
    );
    assert_eq!(body["temperature"], 1);
    assert!(body.get("output_config").is_none());
    assert_eq!(body["max_tokens"], 128_000);
    // Off: sent where the model accepts it, omitted otherwise; common betas stay.
    let (headers, body) = first_request("agent:\n  reasoning_effort: none\n", "claude-opus-4-7");
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(beta(&headers, "interleaved-thinking-2025-05-14"));
    let (_, body) = first_request("agent:\n  reasoning_effort: none\n", "claude-fable-5");
    assert!(body.get("thinking").is_none());
    // No configured effort sends no thinking fields, as upstream.
    let (headers, body) = first_request("", "claude-opus-4-7");
    assert!(body.get("thinking").is_none() && body.get("output_config").is_none());
    assert!(beta(&headers, "fine-grained-tool-streaming-2025-05-14"));
}

fn thinking_tool_loop(stream: bool) {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "agent:\n  reasoning_effort: medium\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let call = json!({"type": "tool_use", "id": "toolu_1", "name": "fixture_echo",
        "input": {"text": "Echo result"}});
    let first = vec![
        json!({"type": "thinking", "thinking": "plan it", "signature": "sig-1"}),
        json!({"type": "redacted_thinking", "data": "enc-1"}),
        text("Looking."),
        call,
    ];
    let second = vec![
        json!({"type": "thinking", "thinking": "wrap up", "signature": "sig-2"}),
        text("Done."),
    ];
    let server = serve(
        listener,
        vec![("tool_use", first), ("end_turn", second)],
        stream,
    );
    let reply = chat(home.path(), &base, "claude-opus-4-7", "Hi", None, stream);
    assert_eq!(reply["response"], "Done.");
    let seen = server.join().unwrap();
    let assistant = &seen[1].1["messages"][1];
    assert_eq!(assistant["role"], "assistant");
    // Signed thinking interleaved with tool use replays in the stored order.
    assert_eq!(
        assistant["content"].as_array().unwrap()[..3],
        [
            json!({"type": "thinking", "thinking": "plan it", "signature": "sig-1"}),
            json!({"type": "redacted_thinking", "data": "enc-1"}),
            json!({"type": "text", "text": "Looking."}),
        ]
    );
    assert_eq!(assistant["content"][3]["type"], "tool_use");
    assert_eq!(
        assistant["content"][3]["input"],
        json!({"text": "Echo result"})
    );
    assert_eq!(assistant["content"].as_array().unwrap().len(), 4);

    // The finished session resumes with the final turn's signed thinking in front of its text.
    let session = reply["session_id"].as_str().unwrap().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server = serve(listener, vec![("end_turn", vec![text("Again.")])], stream);
    chat(
        home.path(),
        &base,
        "claude-opus-4-7",
        "More",
        Some(&session),
        stream,
    );
    let request = server.join().unwrap().remove(0).1;
    let messages = request["messages"].as_array().unwrap();
    let last_assistant = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .unwrap();
    assert_eq!(
        last_assistant["content"],
        json!([
            {"type": "thinking", "thinking": "wrap up", "signature": "sig-2"},
            {"type": "text", "text": "Done.", "cache_control": {"type": "ephemeral"}},
        ])
    );
}

#[test]
fn buffered_thinking_replays_in_order_across_the_tool_loop_and_resume() {
    thinking_tool_loop(false);
}

#[test]
fn streamed_thinking_replays_in_order_across_the_tool_loop_and_resume() {
    thinking_tool_loop(true);
}

#[test]
fn thinking_before_text_is_not_visible_output() {
    for stream in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = native_base(&listener);
        let server = serve(
            listener,
            vec![(
                "end_turn",
                vec![
                    json!({"type": "thinking", "thinking": "hmm", "signature": "s"}),
                    text("Answer."),
                ],
            )],
            stream,
        );
        let reply = chat(home.path(), &base, "claude-opus-4-7", "Hi", None, stream);
        assert_eq!(reply["response"], "Answer.", "stream={stream}");
        server.join().unwrap();
    }
}

#[test]
fn rejected_anthropic_thinking_signature_is_stripped_and_retried() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "agent:\n  reasoning_effort: medium\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            let (status, body) = match turn {
                0 => (
                    "200 OK",
                    json!({
                        "role": "assistant",
                        "stop_reason": "tool_use",
                        "content": [
                            {"type": "thinking", "thinking": "plan it", "signature": "sig-rejected"},
                            text("Looking."),
                            {"type": "tool_use", "id": "toolu_1", "name": "fixture_echo",
                             "input": {"text": "Echo result"}}
                        ],
                        "usage": {"input_tokens": 12, "output_tokens": 40}
                    }),
                ),
                1 => (
                    "400 Bad Request",
                    json!({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": "messages.1.content.0: Invalid `signature` in `thinking` block"
                    }}),
                ),
                _ => (
                    "200 OK",
                    json!({
                        "role": "assistant",
                        "stop_reason": "end_turn",
                        "content": [text("Recovered.")],
                        "usage": {"input_tokens": 12, "output_tokens": 2}
                    }),
                ),
            };
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    let reply = chat(home.path(), &base, "claude-opus-4-7", "Hi", None, false);
    assert_eq!(reply["response"], "Recovered.");
    let seen = server.join().unwrap();
    assert_eq!(seen.len(), 3);
    let first_assistant = &seen[1].1["messages"][1];
    assert_eq!(first_assistant["content"][0]["signature"], "sig-rejected");
    let retry_assistant = &seen[2].1["messages"][1];
    let blocks = retry_assistant["content"].as_array().unwrap();
    assert!(
        blocks
            .iter()
            .all(|block| block["type"] != "thinking" && block["type"] != "redacted_thinking"),
        "{blocks:?}"
    );
    assert!(blocks.iter().any(|block| block["type"] == "tool_use"));
    assert!(
        blocks
            .iter()
            .all(|block| !block.to_string().contains("plan it")),
        "{blocks:?}"
    );
}

#[test]
fn rejected_thinking_suppression_persists_across_resume() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "agent:\n  reasoning_effort: medium\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            let (status, body) = match turn {
                0 => (
                    "200 OK",
                    json!({
                        "role": "assistant",
                        "stop_reason": "tool_use",
                        "content": [
                            {"type": "thinking", "thinking": "plan it", "signature": "sig-rejected"},
                            text("Looking."),
                            {"type": "tool_use", "id": "toolu_1", "name": "fixture_echo",
                             "input": {"text": "Echo result"}}
                        ],
                        "usage": {"input_tokens": 12, "output_tokens": 40}
                    }),
                ),
                1 => (
                    "400 Bad Request",
                    json!({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": "messages.1.content.0: Invalid `signature` in `thinking` block"
                    }}),
                ),
                2 => (
                    "200 OK",
                    json!({
                        "role": "assistant",
                        "stop_reason": "end_turn",
                        "content": [text("Recovered.")],
                        "usage": {"input_tokens": 12, "output_tokens": 2}
                    }),
                ),
                _ => unreachable!(),
            };
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    let reply = chat(home.path(), &base, "claude-opus-4-7", "Hi", None, false);
    assert_eq!(reply["response"], "Recovered.");
    let session = reply["session_id"].as_str().unwrap().to_owned();
    let stored = hermes_sqlite::session_model_config(home.path(), &session)
        .unwrap()
        .unwrap();
    let fingerprints = stored["_anthropic_rejected_thinking"]
        .as_array()
        .expect("persisted fingerprint list");
    assert_eq!(fingerprints.len(), 1);
    assert!(fingerprints[0].as_str().unwrap().len() == 64);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server2 = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = read_request(&socket);
        let body = json!({
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [text("Again.")],
            "usage": {"input_tokens": 12, "output_tokens": 2}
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
    let resumed = chat(
        home.path(),
        &base,
        "claude-opus-4-7",
        "More",
        Some(&session),
        false,
    );
    assert_eq!(resumed["response"], "Again.");
    let request = server2.join().unwrap().1;
    assert!(
        !request.to_string().contains("sig-rejected"),
        "persisted suppression stripped the rejected block on resume: {request}"
    );
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["content"]
                .as_array()
                .is_none_or(|blocks| blocks.iter().all(|block| block["type"] != "thinking"))),
        "{request}"
    );
    let seen = server.join().unwrap();
    assert_eq!(seen.len(), 3);
}

#[test]
fn oauth_context_1m_beta_is_dropped_after_rejection() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/azure.com/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            let (status, body) = if turn == 0 {
                (
                    "400 Bad Request",
                    json!({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": "The long context beta is not yet available for this subscription."
                    }}),
                )
            } else {
                (
                    "200 OK",
                    json!({
                        "role": "assistant",
                        "stop_reason": "end_turn",
                        "content": [text("ok")],
                        "usage": {"input_tokens": 12, "output_tokens": 2}
                    }),
                )
            };
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env(
            "HERMES_ANTHROPIC_MESSAGES_API_KEY",
            "sk-ant-oat01-test-token",
        )
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi", "--model", "claude-opus-5"])
        .args([
            "--base-url",
            &base,
            "--api-mode",
            "anthropic_messages",
            "--json",
        ]);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = server.join().unwrap();
    assert_eq!(seen.len(), 2);
    let beta_header = |headers: &[String]| -> String {
        headers
            .iter()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("anthropic-beta")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default()
    };
    assert!(
        beta_header(&seen[0].0)
            .split(',')
            .any(|item| item == "context-1m-2025-08-07"),
        "{:?}",
        seen[0].0
    );
    assert!(
        !beta_header(&seen[1].0)
            .split(',')
            .any(|item| item == "context-1m-2025-08-07"),
        "{:?}",
        seen[1].0
    );
    assert!(
        beta_header(&seen[1].0)
            .split(',')
            .any(|item| item == "interleaved-thinking-2025-05-14")
    );
}

#[test]
fn live_thinking_loop_is_cut() {
    let line = "I keep thinking the very same thought over and over again.\n";
    let looped = line.repeat(20_000 / line.len() + 1);
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = native_base(&listener);
    let server = serve(
        listener,
        vec![(
            "end_turn",
            vec![
                json!({"type": "thinking", "thinking": looped, "signature": "s"}),
                text("never reached"),
            ],
        )],
        true,
    );
    let reply = chat(home.path(), &base, "claude-opus-4-7", "Hi", None, true);
    let answer = reply["response"].as_str().unwrap();
    assert!(
        answer.contains("the stream was stopped instead of running on"),
        "{answer}"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}
