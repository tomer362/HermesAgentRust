#![forbid(unsafe_code)]

//! Reasoning display channel against loopback providers: streamed
//! `reasoning_content` / `reasoning_details` summary parts, Responses summary
//! deltas and reasoning items, durable replay, and `display.show_reasoning`
//! gating on the CLI.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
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
        .unwrap_or(0);
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    serde_json::from_slice(&request).unwrap_or(Value::Null)
}

fn write_json(socket: &mut std::net::TcpStream, status: &str, body: &Value) {
    let body = body.to_string();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn write_sse(socket: &mut std::net::TcpStream, frames: &[Value], done: bool) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    for frame in frames {
        write!(socket, "data: {frame}\n\n").unwrap();
    }
    if done {
        write!(socket, "data: [DONE]\n\n").unwrap();
    }
}

fn run_chat(
    home: &Path,
    base: &str,
    model: &str,
    api_mode: &str,
    resume: Option<&str>,
    stream: bool,
    json_output: bool,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", "Hi"]);
    if let Some(id) = resume {
        command.args(["--resume", id]);
    }
    command.args([
        "--model",
        model,
        "--base-url",
        base,
        "--api-mode",
        api_mode,
        "--fixture-tools",
    ]);
    if stream {
        command.arg("--stream");
    }
    if json_output {
        command.arg("--json");
    }
    command.output().unwrap()
}

fn json_events(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn committed(events: &[Value]) -> &Value {
    events
        .iter()
        .find(|event| event["type"] == "committed")
        .expect("committed event")
}

fn reasoning_text(events: &[Value]) -> String {
    events
        .iter()
        .filter(|event| event["type"] == "reasoning")
        .map(|event| event["delta"].as_str().unwrap_or_default())
        .collect()
}

#[test]
fn chat_stream_reasoning_details_emit_boundaries_and_replay() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            if turn == 0 {
                write_sse(
                    &mut socket,
                    &[
                        json!({"choices":[{"index":0,"delta":{
                            "reasoning_details":[{"type":"reasoning.summary","summary":"**One**"}]
                        },"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{
                            "reasoning_details":[{"type":"reasoning.summary","summary":"**Two**"}]
                        },"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{"content":"Answer."},"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ],
                    true,
                );
            } else {
                write_json(
                    &mut socket,
                    "200 OK",
                    &json!({"choices":[{"message":{"role":"assistant","content":"Again."},"finish_reason":"stop"}]}),
                );
            }
        }
        seen
    });
    let home = tempfile::tempdir().unwrap();
    let first = run_chat(
        home.path(),
        &base,
        "test-model",
        "chat_completions",
        None,
        true,
        true,
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let events = json_events(&first);
    assert_eq!(reasoning_text(&events), "**One**\n\n**Two**");
    assert_eq!(committed(&events)["response"], "Answer.");
    let session = committed(&events)["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let second = run_chat(
        home.path(),
        &base,
        "test-model",
        "chat_completions",
        Some(&session),
        false,
        true,
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let events = json_events(&second);
    assert_eq!(committed(&events)["response"], "Again.");
    let seen = server.join().unwrap();
    let assistant = seen[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["reasoning_content"], "**One**\n\n**Two**");
    assert_eq!(assistant["reasoning"], "**One**\n\n**Two**");
}

fn reasoning_chat_script(listener: TcpListener, count: usize) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for _ in 0..count {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&socket);
            if request["stream"] == true {
                write_sse(
                    &mut socket,
                    &[
                        json!({"choices":[{"index":0,"delta":{"reasoning_content":"private plan"},
                            "finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{"content":"Visible."},"finish_reason":null}]}),
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ],
                    true,
                );
            } else {
                write_json(
                    &mut socket,
                    "200 OK",
                    &json!({"choices":[{"message":{
                        "role":"assistant","content":"Visible.","reasoning_content":"private plan"
                    },"finish_reason":"stop"}]}),
                );
            }
        }
    })
}

#[test]
fn show_reasoning_gates_cli_text_and_json_events() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = reasoning_chat_script(listener, 3);

    let shown = tempfile::tempdir().unwrap();
    std::fs::write(shown.path().join("config.yaml"), "").unwrap();
    let output = run_chat(
        shown.path(),
        &base,
        "test-model",
        "chat_completions",
        None,
        true,
        false,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("[thinking] private plan"), "{stdout}");
    assert!(stdout.contains("Visible."), "{stdout}");

    let hidden = tempfile::tempdir().unwrap();
    std::fs::write(
        hidden.path().join("config.yaml"),
        "display:\n  show_reasoning: false\n",
    )
    .unwrap();
    let output = run_chat(
        hidden.path(),
        &base,
        "test-model",
        "chat_completions",
        None,
        true,
        false,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("private plan"), "{stdout}");
    assert!(!stdout.contains("[thinking]"), "{stdout}");
    assert!(stdout.contains("Visible."), "{stdout}");

    let output = run_chat(
        hidden.path(),
        &base,
        "test-model",
        "chat_completions",
        None,
        true,
        true,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = json_events(&output);
    assert_eq!(reasoning_text(&events), "");
    assert_eq!(committed(&events)["response"], "Visible.");
    server.join().unwrap();
}

#[test]
fn responses_stream_and_buffered_reasoning_reach_the_cli_channel() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&socket);
            assert_eq!(request["stream"] == true, turn == 0);
            if turn == 0 {
                write_sse(
                    &mut socket,
                    &[
                        json!({"type":"response.reasoning_summary_text.delta","summary_index":0,
                            "delta":"**Step one**"}),
                        json!({"type":"response.reasoning_summary_text.delta","summary_index":1,
                            "delta":"**Step two**"}),
                        json!({"type":"response.output_text.delta","delta":"Done."}),
                        json!({"type":"response.completed","response":{
                            "status":"completed",
                            "output":[{"type":"message","role":"assistant",
                                "content":[{"type":"output_text","text":"Done."}]}],
                            "usage":{"input_tokens":5,"output_tokens":2}
                        }}),
                    ],
                    false,
                );
            } else {
                write_json(
                    &mut socket,
                    "200 OK",
                    &json!({
                        "status":"completed",
                        "output":[
                            {"type":"reasoning","summary":[{"type":"summary_text","text":"checked files"}]},
                            {"type":"message","role":"assistant",
                             "content":[{"type":"output_text","text":"Buffered."}]}
                        ],
                        "usage":{"input_tokens":5,"output_tokens":2}
                    }),
                );
            }
        }
    });
    let home = tempfile::tempdir().unwrap();
    let streamed = run_chat(
        home.path(),
        &base,
        "test-model",
        "codex_responses",
        None,
        true,
        true,
    );
    assert!(
        streamed.status.success(),
        "{}",
        String::from_utf8_lossy(&streamed.stderr)
    );
    let events = json_events(&streamed);
    assert_eq!(reasoning_text(&events), "**Step one**\n\n**Step two**");
    assert_eq!(committed(&events)["response"], "Done.");

    let buffered = run_chat(
        home.path(),
        &base,
        "test-model",
        "codex_responses",
        None,
        false,
        true,
    );
    assert!(
        buffered.status.success(),
        "{}",
        String::from_utf8_lossy(&buffered.stderr)
    );
    let events = json_events(&buffered);
    assert_eq!(reasoning_text(&events), "checked files");
    assert_eq!(committed(&events)["response"], "Buffered.");
    server.join().unwrap();
}

#[test]
fn reasoning_timeout_error_includes_guidance() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = read_request(&socket);
        // Drop without a response: a transport disconnect during thinking.
        drop(socket);
    });
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "o3-mini",
            "--base-url",
            &base,
            "--api-mode",
            "chat_completions",
            "--json",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("was thinking for so long"), "{stderr}");
    assert!(
        stderr.contains("providers.provider.models.o3-mini.stale_timeout_seconds: 900"),
        "{stderr}"
    );
}

#[test]
fn anthropic_stream_thinking_emits_reasoning_without_entering_answer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/anthropic.com/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_request(&socket);
        write_sse(
            &mut socket,
            &[
                json!({"type":"message_start","message":{"role":"assistant",
                    "usage":{"input_tokens":2,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"thinking","thinking":""}}),
                json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"thinking_delta","thinking":"hidden thought"}}),
                json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"signature_delta","signature":"sig"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,
                    "content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":1,
                    "delta":{"type":"text_delta","text":"Answer."}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                    "usage":{"output_tokens":3}}),
                json!({"type":"message_stop"}),
            ],
            false,
        );
    });
    let home = tempfile::tempdir().unwrap();
    let output = run_chat(
        home.path(),
        &base,
        "claude-opus-4-7",
        "anthropic_messages",
        None,
        true,
        true,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = json_events(&output);
    assert_eq!(reasoning_text(&events), "hidden thought");
    assert_eq!(committed(&events)["response"], "Answer.");
    server.join().unwrap();
}
