#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

#[test]
fn truncated_anthropic_tool_stream_cannot_dispatch_a_call() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_, request) = read_request(&socket);
        assert_eq!(request["stream"], true);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for frame in [
            json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":20,"cache_read_input_tokens":4}}}),
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"tool_use","id":"toolu_incomplete","name":"fixture_echo","input":{}
            }}),
            json!({"type":"content_block_delta","index":0,"delta":{
                "type":"input_json_delta","partial_json":"{\"text\":\"unexpected\"}"
            }}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}),
        ] {
            write!(socket, "data: {frame}\n\n").unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "anthropic_messages",
            "--fixture-tools",
            "--stream",
            "--json",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ended before message_stop"));
    assert!(output.stdout.is_empty());
}

#[test]
fn successful_streams_report_usage_once_after_provider_completion() {
    use serde_json::{Value, json};

    for (
        mode,
        path,
        credential_name,
        credential,
        frames,
        expected_input,
        expected_read,
        expected_write,
    ) in [
        (
            "chat_completions",
            "/v1/chat/completions",
            "HERMES_CHAT_COMPLETIONS_API_KEY",
            "stream-chat-key",
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":20,"cache_write_tokens":3}}}),
                json!("[DONE]"),
            ],
            77,
            20,
            3,
        ),
        (
            "anthropic_messages",
            "/v1/messages",
            "HERMES_ANTHROPIC_MESSAGES_API_KEY",
            "stream-anthropic-key",
            vec![
                json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":80,"cache_read_input_tokens":20,"cache_creation_input_tokens":4}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Hello"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}),
                json!({"type":"message_stop"}),
            ],
            80,
            20,
            4,
        ),
        (
            "codex_responses",
            "/v1/responses",
            "HERMES_RESPONSES_API_KEY",
            "stream-responses-key",
            vec![
                json!({"type":"response.output_text.delta","delta":"Hello"}),
                json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}],"usage":{"input_tokens":100,"output_tokens":9,"input_tokens_details":{"cached_tokens":20,"cache_write_tokens":3}}}}),
            ],
            77,
            20,
            3,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let path = path.to_owned();
        let expected_credential = credential.to_owned();
        let frames = frames.clone();
        let mode_owned = mode.to_owned();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, request) = read_request(&socket);
            assert_eq!(headers[0].split_whitespace().nth(1).unwrap(), path);
            assert!(
                headers
                    .iter()
                    .any(|header| header.contains(&expected_credential))
            );
            assert_eq!(request["stream"], true);
            assert!(request.get("stream_options").is_none());
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            for frame in frames {
                if mode_owned == "anthropic_messages" {
                    write!(socket, "data: {frame}\n\n").unwrap();
                } else if frame == json!("[DONE]") {
                    write!(socket, "data: [DONE]\n\n").unwrap();
                } else {
                    write!(socket, "data: {frame}\n\n").unwrap();
                }
            }
        });
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env(credential_name, credential)
            .arg("--state-dir")
            .arg(home.path())
            .args([
                "chat",
                "-q",
                "Hi",
                "--model",
                "test",
                "--base-url",
                &base,
                "--api-mode",
                mode,
                "--stream",
                "--json",
            ])
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let usage_events: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "usage")
            .collect();
        assert_eq!(usage_events.len(), 1, "mode={mode}");
        assert_eq!(
            usage_events[0]["input_tokens"], expected_input,
            "mode={mode}"
        );
        assert_eq!(usage_events[0]["output_tokens"], 9, "mode={mode}");
        assert_eq!(
            usage_events[0]["cache_read_tokens"], expected_read,
            "mode={mode}"
        );
        assert_eq!(
            usage_events[0]["cache_write_tokens"], expected_write,
            "mode={mode}"
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "committed" && event["response"] == "Hello")
        );
    }
}

#[test]
fn buffered_provider_usage_is_emitted_once_in_normalized_json_events() {
    use serde_json::{Value, json};

    for (
        mode,
        path,
        credential_name,
        credential,
        usage,
        expected_input,
        expected_read,
        expected_write,
    ) in [
        (
            "chat_completions",
            "/v1/chat/completions",
            "HERMES_CHAT_COMPLETIONS_API_KEY",
            "test-chat-key",
            json!({"prompt_tokens":100,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":20,"cache_write_tokens":3}}),
            77,
            20,
            3,
        ),
        (
            "anthropic_messages",
            "/v1/messages",
            "HERMES_ANTHROPIC_MESSAGES_API_KEY",
            "test-anthropic-key",
            json!({"input_tokens":80,"output_tokens":5,"cache_read_input_tokens":20,"cache_creation_input_tokens":4}),
            80,
            20,
            4,
        ),
        (
            "codex_responses",
            "/v1/responses",
            "HERMES_RESPONSES_API_KEY",
            "test-responses-key",
            json!({"input_tokens":100,"output_tokens":5,"input_tokens_details":{"cached_tokens":20,"cache_write_tokens":3}}),
            77,
            20,
            3,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let path = path.to_owned();
        let mode_owned = mode.to_owned();
        let expected_credential = credential.to_owned();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, request) = read_request(&socket);
            assert_eq!(headers[0].split_whitespace().nth(1).unwrap(), path);
            assert!(
                headers
                    .iter()
                    .any(|header| header.contains(&expected_credential))
            );
            match mode_owned.as_str() {
                "chat_completions" => assert_eq!(request["stream"], false),
                "anthropic_messages" => assert_eq!(request["max_tokens"], 128000),
                "codex_responses" => assert_eq!(request["store"], false),
                _ => unreachable!(),
            }
            let body = match mode_owned.as_str() {
                "chat_completions" => json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Hello"}}],"usage":usage}),
                "anthropic_messages" => json!({"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Hello"}],"usage":usage}),
                "codex_responses" => json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}],"usage":usage}),
                _ => unreachable!(),
            }.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env(credential_name, credential)
            .arg("--state-dir")
            .arg(home.path())
            .args([
                "chat",
                "-q",
                "Hi",
                "--model",
                "test",
                "--base-url",
                &base,
                "--api-mode",
                mode,
                "--json",
            ])
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let events: Vec<Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let usage_events: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "usage")
            .collect();
        assert_eq!(usage_events.len(), 1, "mode={mode}");
        assert_eq!(
            usage_events[0]["input_tokens"], expected_input,
            "mode={mode}"
        );
        assert_eq!(usage_events[0]["output_tokens"], 5, "mode={mode}");
        assert_eq!(
            usage_events[0]["cache_read_tokens"], expected_read,
            "mode={mode}"
        );
        assert_eq!(
            usage_events[0]["cache_write_tokens"], expected_write,
            "mode={mode}"
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "committed" && event["response"] == "Hello")
        );
    }
}

#[test]
fn buffered_usage_does_not_change_plain_cli_output() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = read_request(&socket);
        let body = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Hello"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}}).to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "chat_completions",
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Hello\n");
}

#[test]
fn anthropic_messages_replays_parallel_tool_results_in_one_user_message() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "platform_toolsets:\n  cli: []\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, request) = read_request(&socket);
            assert_eq!(headers[0], "POST /v1/messages HTTP/1.1");
            assert!(
                headers
                    .iter()
                    .any(|header| header.eq_ignore_ascii_case("anthropic-version: 2023-06-01"))
            );
            assert!(
                headers
                    .iter()
                    .any(|header| header == "x-api-key: test-only-key")
            );
            assert_eq!(request["max_tokens"], 8192);
            assert_eq!(request["tools"][0]["input_schema"]["type"], "object");
            assert_eq!(request["tools"][0]["name"], "fixture_echo");
            let messages = request["messages"].as_array().unwrap();
            let reply = if turn == 0 {
                assert_eq!(messages, &[json!({"role":"user","content":[
                    {"type":"text","text":"Hi","cache_control":{"type":"ephemeral"}}
                ]})]);
                json!({"role":"assistant","stop_reason":"tool_use","content":[
                    {"type":"tool_use","id":"toolu_first","name":"fixture_echo","input":{"text":"a"}},
                    {"type":"tool_use","id":"toolu_second","name":"fixture_echo","input":{"text":"b"}}
                ]})
            } else {
                assert_eq!(messages.len(), 3);
                assert_eq!(messages[1]["content"][0]["id"], "toolu_first");
                // The persisted runtime identity splits the system prompt into static-prefix and
                // suffix blocks, consuming two breakpoints; the last two history messages carry
                // the remaining two.
                let marker = json!({"type":"ephemeral"});
                assert_eq!(request["system"][0]["cache_control"], marker);
                assert_eq!(request["system"][1]["cache_control"], marker);
                assert!(messages[0]["content"][0].get("cache_control").is_none());
                assert!(messages[1]["content"][0].get("cache_control").is_none());
                assert!(messages[1]["content"][1].get("cache_control").is_none());
                assert_eq!(messages[2], json!({"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"toolu_first","content":"a","cache_control":marker},
                    {"type":"tool_result","tool_use_id":"toolu_second","content":"b","cache_control":marker}
                ]}));
                json!({"role":"assistant","stop_reason":"end_turn","content":[
                    {"type":"text","text":"Hello"},{"type":"text","text":"there."}
                ]})
            }.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_ANTHROPIC_MESSAGES_API_KEY", "test-only-key")
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "claude-3-5-haiku-20241022",
            "--base-url",
            &base,
            "--api-mode",
            "anthropic_messages",
            "--fixture-tools",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(committed["response"], "Hello\nthere.");
}

#[test]
fn codex_responses_preserves_preamble_and_replays_function_output() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, request) = read_request(&socket);
            assert_eq!(headers[0], "POST /v1/responses HTTP/1.1");
            assert!(
                headers
                    .iter()
                    .any(|header| header == "authorization: Bearer test-only-key")
            );
            assert_eq!(request["store"], false);
            assert_eq!(request["tools"][0]["type"], "function");
            assert_eq!(request["tools"][0]["name"], "fixture_echo");
            if turn == 0 {
                assert_eq!(
                    request["input"],
                    json!([{"type":"message","role":"user","content":"Hi"}])
                );
                assert_eq!(request["tools"][0]["strict"], false);
                let body = json!({"status":"completed","output":[
                    {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking first."}]},
                    {"type":"function_call","status":"completed","call_id":"call_first","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#}
                ]}).to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            } else {
                assert_eq!(
                    request["input"][0],
                    json!({"type":"message","role":"user","content":"Hi"})
                );
                assert_eq!(
                    request["input"][1],
                    json!({
                        "type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":"Checking first."}]
                    })
                );
                assert_eq!(
                    request["input"][2],
                    json!({"type":"function_call","call_id":"call_first","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#})
                );
                assert_eq!(
                    request["input"][3],
                    json!({"type":"function_call_output","call_id":"call_first","output":"Echo result"})
                );
                let body = r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}]}"#;
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("OPENAI_API_KEY", "ambient-key-must-not-win")
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
            "--fixture-tools",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(committed["response"], "Done.");
}

#[test]
fn compatible_responses_endpoint_ignores_ambient_openai_key() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (headers, request) = read_request(&socket);
        assert_eq!(headers[0], "POST /v1/responses HTTP/1.1");
        assert!(
            headers
                .iter()
                .all(|header| !header.to_ascii_lowercase().starts_with("authorization:"))
        );
        assert_eq!(request["input"][0]["content"], "Hi");
        let body = r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("OPENAI_API_KEY", "ambient-key-must-not-leak")
        .env_remove("HERMES_RESPONSES_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Hello\n");
    server.join().unwrap();
}

#[test]
fn incomplete_responses_with_complete_function_call_do_not_dispatch() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_, request) = read_request(&socket);
        assert_eq!(request["store"], false);
        let body = json!({"status":"incomplete","output":[
            {"type":"function_call","status":"completed","call_id":"call_incomplete","name":"fixture_echo","arguments":r#"{"text":"must not run"}"#}
        ]}).to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env_remove("OPENAI_API_KEY")
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
            "--fixture-tools",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("truncated (incomplete)"));
    assert!(output.stdout.is_empty());
    server.join().unwrap();
}

#[test]
fn failed_responses_do_not_echo_provider_error_body() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let _ = read_request(&socket);
        let body =
            r#"{"status":"failed","error":{"message":"provider-secret-detail"},"output":[]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("response failed"), "{stderr}");
    assert!(!stderr.contains("provider-secret-detail"), "{stderr}");
    server.join().unwrap();
}

#[test]
fn streamed_codex_responses_replays_only_after_completed_terminal_event() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, request) = read_request(&socket);
            assert_eq!(headers[0], "POST /v1/responses HTTP/1.1");
            assert_eq!(request["stream"], true);
            if turn == 0 {
                assert_eq!(request["input"][0]["content"], "Hi");
            } else {
                assert_eq!(
                    request["input"][1]["content"],
                    json!([{"type":"output_text","text":"I will check."}])
                );
                assert_eq!(request["input"][1]["status"], "completed");
                assert_eq!(request["input"][2]["call_id"], "call_stream");
                assert_eq!(request["input"][3]["output"], "Echo result");
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let events = if turn == 0 {
                vec![
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_a","role":"assistant","phase":"final_answer","content":[]}}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_a","delta":"I will check."}),
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_a","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"I will check."}]}}),
                    json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_stream","call_id":"call_stream","name":"fixture_echo","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_stream","delta":"{\"text\":\"Echo result\"}"}),
                    json!({"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","id":"fc_stream","call_id":"call_stream","name":"fixture_echo","arguments":"{\"text\":\"Echo result\"}","status":"completed"}}),
                    json!({"type":"response.completed","response":{"status":"completed","output":null}}),
                ]
            } else {
                vec![
                    json!({"type":"response.output_text.delta","delta":"Done."}),
                    json!({"type":"response.completed","response":{"status":"completed","output":null}}),
                ]
            };
            for event in events {
                write!(socket, "data: {event}\n\n").unwrap();
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
            "--fixture-tools",
            "--stream",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(committed["response"], "Done.");
}

#[test]
fn streamed_responses_ignores_pending_call_missing_from_terminal_output() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (_, request) = read_request(&socket);
        assert_eq!(request["stream"], true);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        for frame in [
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_partial","call_id":"call_partial","name":"fixture_echo","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_partial","delta":r#"{"text":"must not run"}"#}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"No tool was completed."}]}
            ]}}),
        ] {
            write!(socket, "data: {frame}\n\n").unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
            "--fixture-tools",
            "--stream",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(committed["response"], "No tool was completed.");
}

#[test]
fn streamed_responses_without_terminal_output_only_replays_done_calls() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(request["stream"], true);
            if turn == 0 {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for frame in [
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_done","call_id":"call_done","name":"fixture_echo","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_done","delta":r#"{"text":"first only"}"#}),
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_done","call_id":"call_done","name":"fixture_echo","arguments":r#"{"text":"first only"}"#,"status":"completed"}}),
                    json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","id":"fc_pending","call_id":"call_pending","name":"fixture_echo","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_pending","delta":r#"{"text":"must not run"}"#}),
                    json!({"type":"response.completed","response":{"status":"completed","output":null}}),
                ] {
                    write!(socket, "data: {frame}\n\n").unwrap();
                }
            } else {
                assert_eq!(
                    request["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|item| item["type"] == "function_call")
                        .count(),
                    1
                );
                assert_eq!(
                    request["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|item| item["type"] == "function_call_output")
                        .count(),
                    1
                );
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for frame in [
                    json!({"type":"response.output_text.delta","delta":"Done."}),
                    json!({"type":"response.completed","response":{"status":"completed","output":null}}),
                ] {
                    write!(socket, "data: {frame}\n\n").unwrap();
                }
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
            "--fixture-tools",
            "--stream",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let committed: serde_json::Value =
        serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(committed["response"], "Done.");
}

#[test]
fn streamed_codex_responses_never_dispatches_before_success_terminal() {
    use serde_json::json;

    for terminal in ["truncated", "failed", "incomplete"] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let terminal = terminal.to_owned();
        let server_terminal = terminal.clone();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(request["stream"], true);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            write!(socket, "data: {}\n\n", json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_pending","call_id":"call_pending","name":"fixture_echo","arguments":""}})).unwrap();
            if server_terminal == "failed" {
                write!(socket, "data: {}\n\n", json!({"type":"response.failed","response":{"status":"failed","error":{"message":"provider failed"}}})).unwrap();
            } else if server_terminal == "incomplete" {
                write!(socket, "data: {}\n\n", json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\\\"text\\\":\\\"must not run\\\"}"})).unwrap();
                write!(socket, "data: {}\n\n", json!({"type":"response.completed","response":{"status":"incomplete","output":null}})).unwrap();
            }
        });
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HERMES_RESPONSES_API_KEY", "test-only-key")
            .arg("--state-dir")
            .arg(home.path())
            .args([
                "chat",
                "-q",
                "Hi",
                "--model",
                "test",
                "--base-url",
                &base,
                "--api-mode",
                "codex_responses",
                "--fixture-tools",
                "--stream",
                "--json",
            ])
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(
            !output.status.success(),
            "{terminal} stream unexpectedly succeeded"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        if terminal == "failed" {
            assert!(stderr.contains("response failed"), "{stderr}");
        } else if terminal == "incomplete" {
            assert!(stderr.contains("truncated (incomplete)"), "{stderr}");
        } else {
            assert!(
                stderr.contains("ended before response.completed"),
                "{stderr}"
            );
        }
        assert!(
            output.stdout.is_empty(),
            "a pending tool call was dispatched"
        );
    }
}

#[test]
fn anthropic_messages_withholds_ambient_key_from_custom_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (headers, request) = read_request(&socket);
        assert_eq!(headers[0], "POST /v1/messages HTTP/1.1");
        assert!(
            headers
                .iter()
                .all(|header| { !header.to_ascii_lowercase().starts_with("x-api-key:") })
        );
        assert_eq!(
            request["messages"][0]["content"],
            serde_json::json!([{"type":"text","text":"Hi","cache_control":{"type":"ephemeral"}}])
        );
        let body = r#"{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Hello"}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("ANTHROPIC_API_KEY", "ambient-unrelated-test-key")
        .env_remove("HERMES_ANTHROPIC_MESSAGES_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "claude-3-5-haiku-20241022",
            "--base-url",
            &base,
            "--api-mode",
            "anthropic_messages",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Hello\n");
    server.join().unwrap();
}

#[test]
fn custom_provider_ignores_ambient_openai_key() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "platform_toolsets:\n  cli: []\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (headers, request) = read_request(&socket);
        assert_eq!(headers[0], "POST /v1/chat/completions HTTP/1.1");
        assert!(
            headers
                .iter()
                .all(|line| !line.to_ascii_lowercase().starts_with("authorization:"))
        );
        assert_eq!(
            request["messages"][0]["content"],
            format!(
                "{}\n\nModel: test\nPlatform: cli",
                hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
            )
        );
        assert_eq!(request["messages"][1]["content"], "Hi");
        assert_eq!(request["stream"], false);
        assert!(request.get("tools").is_none());
        let body = r#"{"choices":[{"finish_reason":"STOP","message":{"role":"assistant","content":"Hello","tool_calls":null}}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("OPENAI_API_KEY", "unrelated-test-key")
        .env_remove("HERMES_CHAT_COMPLETIONS_API_KEY")
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi", "--model", "test", "--base-url", &base])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Hello\n");
    server.join().unwrap();
}

#[test]
fn streams_before_completion_and_does_not_commit_truncated_replies() {
    use std::process::Stdio;
    use std::sync::mpsc;

    for complete in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (release, wait) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(request["stream"], true);

            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            write!(
                socket,
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"Hel\"}}}}]}}\r\n\r\n"
            )
            .unwrap();
            wait.recv_timeout(Duration::from_secs(8))
                .expect("first delta was not delivered");
            if complete {
                write!(socket, "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"lo\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n").unwrap();
            }
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .arg("--state-dir")
            .arg(home.path())
            .args([
                "chat",
                "-q",
                "Hi",
                "--model",
                "test",
                "--base-url",
                &base,
                "--stream",
                "--json",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let first: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(first["delta"], "Hel");
        release.send(()).unwrap();
        let rest: Vec<serde_json::Value> = reader
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        let output = child.wait_with_output().unwrap();
        server.join().unwrap();
        assert_eq!(
            output.status.success(),
            complete,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        if complete {
            assert_eq!(rest[0]["delta"], "lo");
            assert_eq!(rest[1]["type"], "committed");
            assert_eq!(rest[1]["response"], "Hello");
        } else {
            assert!(rest.is_empty());
        }
    }
}

fn read_request(socket: &std::net::TcpStream) -> (Vec<String>, serde_json::Value) {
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
    let request = serde_json::from_slice(&request).unwrap();
    (headers, request)
}

#[test]
fn streamed_tool_fragments_replay_in_call_index_order() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        "platform_toolsets:\n  cli: []\n",
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(request["tools"][0]["function"]["name"], "fixture_echo");
            let frames = if turn == 0 {
                vec![
                    json!({"choices":[{"index":0,"delta":{"content":"Checking twice.","tool_calls":[
                        {"index":1,"id":"second","type":"function","function":{"name":"fixture_echo","arguments":"{\"text\":\"b"}},
                        {"index":0,"id":"first","type":"function","function":{"name":"fixture_echo","arguments":"{\"text\":\"a"}}
                    ]}}]}),
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[
                        {"index":0,"function":{"arguments":"\"}"}},
                        {"index":1,"function":{"arguments":"\"}"}}
                    ]},"finish_reason":"tool_calls"}]}),
                ]
            } else {
                let messages = request["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 5);
                assert_eq!(messages[0]["role"], "system");
                assert_eq!(messages[2]["content"], "Checking twice.");
                assert_eq!(messages[2]["tool_calls"][0]["id"], "first");
                assert_eq!(messages[2]["tool_calls"][1]["id"], "second");
                assert_eq!(
                    messages[3],
                    json!({"role":"tool","tool_call_id":"first","content":"a"})
                );
                assert_eq!(
                    messages[4],
                    json!({"role":"tool","tool_call_id":"second","content":"b"})
                );
                vec![
                    json!({"choices":[{"index":0,"delta":{"content":"Done"},"finish_reason":"stop"}]}),
                ]
            };
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            for frame in frames {
                write!(socket, "data: {frame}\n\n").unwrap();
            }
            write!(socket, "data: [DONE]\n\n").unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Hi",
            "--model",
            "test",
            "--base-url",
            &base,
            "--stream",
            "--fixture-tools",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let events: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["delta"], "Checking twice.");
    assert_eq!(events[1]["id"], "first");
    assert_eq!(events[3]["id"], "second");
    assert_eq!(events.last().unwrap()["response"], "Done");
}

#[test]
fn provider_advertises_and_invokes_only_the_selected_native_toolset() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../tools/src/todo_schema.json")).unwrap();
        for (step, body) in [
            r#"{"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":"I will check the list.","tool_calls":[{"id":"out-of-scope","type":"function","function":{"name":"fixture_echo","arguments":"{}"}},{"id":"todo-1","type":"function","function":{"name":"todo_list","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"No tasks."}}]}"#,
        ].into_iter().enumerate() {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(
                request["tools"],
                serde_json::json!([{"type": "function", "function": schema}])
            );
            if step == 1 {
                assert_eq!(request["messages"][0]["role"], "system");
                assert_eq!(request["messages"][1]["content"], "List tasks");
                assert_eq!(request["messages"][2]["content"], "I will check the list.");
                let blocked = &request["messages"][3];
                assert_eq!(blocked["role"], "tool");
                assert_eq!(blocked["tool_call_id"], "out-of-scope");
                let refusal: serde_json::Value =
                    serde_json::from_str(blocked["content"].as_str().unwrap()).unwrap();
                assert!(refusal["error"].as_str().unwrap().contains("fixture_echo"));

                let result = &request["messages"][4];
                assert_eq!(result["role"], "tool");
                assert_eq!(result["tool_call_id"], "todo-1");
                let content: serde_json::Value =
                    serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                assert_eq!(content["todos"], serde_json::json!([]));
                assert_eq!(content["revision"], 0);
            }
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "List tasks",
            "--model",
            "test",
            "--base-url",
            &base,
            "--toolset",
            "todo",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"I will check the list.\nNo tasks.\n");
    server.join().unwrap();
}

fn responses_reasoning_roundtrip(stream: bool) {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (_, request) = read_request(&socket);
            assert_eq!(request["store"], false);
            assert_eq!(request["include"], json!(["reasoning.encrypted_content"]));
            assert_eq!(
                request["reasoning"],
                json!({"effort":"medium","summary":"auto"})
            );
            let user = |text: &str| json!({"type":"message","role":"user","content":text});
            let first = json!({"type":"reasoning","encrypted_content":"blob-one","summary":[{"type":"summary_text","text":"plan"}]});
            let call = json!({"type":"function_call","call_id":"call_r","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#});
            let result =
                json!({"type":"function_call_output","call_id":"call_r","output":"Echo result"});
            let second = json!({"type":"reasoning","encrypted_content":"blob-two","summary":[]});
            let answer = json!({
                "type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"Done."}]
            });
            let (expected, items) = match turn {
                0 => (
                    vec![user("Hi")],
                    vec![
                        json!({"type":"reasoning","id":"rs_1","encrypted_content":"blob-one","summary":[{"type":"summary_text","text":"plan"}]}),
                        json!({"type":"reasoning","id":"rs_tmp_skip","encrypted_content":"transient","summary":[]}),
                        json!({"type":"reasoning","id":"rs_plain","summary":[]}),
                        json!({"type":"function_call","status":"completed","call_id":"call_r","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#}),
                    ],
                ),
                1 => (
                    vec![user("Hi"), first, call, result],
                    vec![
                        json!({"type":"reasoning","id":"rs_2","encrypted_content":"blob-two"}),
                        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]}),
                    ],
                ),
                _ => (
                    vec![
                        user("Hi"),
                        first,
                        call,
                        result,
                        second,
                        answer,
                        user("Again"),
                    ],
                    vec![
                        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fine."}]}),
                    ],
                ),
            };
            assert_eq!(request["input"], json!(expected), "turn {turn}");
            if stream {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for (index, item) in items.iter().enumerate() {
                    let event = json!({"type":"response.output_item.done","output_index":index,"item":item});
                    write!(socket, "data: {event}\n\n").unwrap();
                }
                let event = json!({"type":"response.completed","response":{"status":"completed","output":null}});
                write!(socket, "data: {event}\n\n").unwrap();
            } else {
                let body = json!({"status":"completed","output":items}).to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
    });
    let run = |query: &str, resume: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env("HERMES_RESPONSES_API_KEY", "test-only-key")
            .arg("--state-dir")
            .arg(home.path())
            .args(["chat", "-q", query]);
        if let Some(id) = resume {
            command.args(["--resume", id]);
        }
        command.args([
            "--model",
            "test",
            "--base-url",
            &base,
            "--api-mode",
            "codex_responses",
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
        serde_json::from_str::<serde_json::Value>(stdout.lines().last().unwrap()).unwrap()
    };
    let committed = run("Hi", None);
    assert_eq!(committed["response"], "Done.");
    let id = committed["session_id"].as_str().unwrap().to_owned();
    let committed = run("Again", Some(&id));
    assert_eq!(committed["response"], "Fine.");
    server.join().unwrap();
}

#[test]
fn buffered_responses_replays_encrypted_reasoning_across_resume() {
    responses_reasoning_roundtrip(false);
}

#[test]
fn streamed_responses_replays_encrypted_reasoning_across_resume() {
    responses_reasoning_roundtrip(true);
}

/// Serve one scripted Responses reply per request and return the requests.
fn serve_responses(
    replies: Vec<Vec<serde_json::Value>>,
    stream: bool,
) -> (String, thread::JoinHandle<Vec<serde_json::Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for items in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            requests.push(read_request(&socket).1);
            if stream {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for (index, item) in items.iter().enumerate() {
                    let event = serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item});
                    write!(socket, "data: {event}\n\n").unwrap();
                }
                let event = serde_json::json!({"type":"response.completed","response":{"status":"completed","output":null}});
                write!(socket, "data: {event}\n\n").unwrap();
            } else {
                let body = serde_json::json!({"status":"completed","output":items}).to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        requests
    });
    (base, server)
}

fn responses_chat(
    home: &std::path::Path,
    base: &str,
    query: &str,
    resume: Option<&str>,
    stream: bool,
) -> serde_json::Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", query]);
    if let Some(id) = resume {
        command.args(["--resume", id]);
    }
    command.args([
        "--model",
        "test",
        "--base-url",
        base,
        "--api-mode",
        "codex_responses",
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

#[test]
fn responses_reasoning_fields_follow_profile_effort() {
    use serde_json::json;

    let message =
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]});
    let enabled = |effort: &str| Some(json!({"effort":effort,"summary":"auto"}));
    let encrypted = json!(["reasoning.encrypted_content"]);
    for (config, reasoning, include) in [
        (
            "agent:\n  reasoning_effort: high\n",
            enabled("high"),
            encrypted.clone(),
        ),
        (
            "agent:\n  reasoning_effort: low\n  reasoning_overrides:\n    test: high\n",
            enabled("high"),
            encrypted.clone(),
        ),
        (
            "agent:\n  reasoning_effort: ultra\n",
            enabled("xhigh"),
            encrypted.clone(),
        ),
        (
            "agent:\n  reasoning_effort: none\n",
            Some(json!({"effort":"none"})),
            json!([]),
        ),
        (
            "agent:\n  reasoning_effort: false\n",
            Some(json!({"effort":"none"})),
            json!([]),
        ),
        (
            "agent:\n  reasoning_effort: hgih\n",
            enabled("medium"),
            encrypted,
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.yaml"), config).unwrap();
        let (base, server) = serve_responses(vec![vec![message.clone()]], false);
        responses_chat(home.path(), &base, "Hi", None, false);
        let request = server.join().unwrap().remove(0);
        assert_eq!(request.get("reasoning"), reasoning.as_ref(), "{config}");
        assert_eq!(request["include"], include, "{config}");
    }
}

const THINKING_NUDGE: &str = "[System: Your previous response contained only internal reasoning and never produced a visible answer or tool call. Do not keep thinking. Produce your final answer as plain text now (or make the tool call you were planning).]";

fn reasoning_only_roundtrip(stream: bool) {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let only =
        json!({"type":"reasoning","id":"rs_only","encrypted_content":"blob-only","summary":[]});
    let answer = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Now answering."}]});
    let (base, server) =
        serve_responses(vec![vec![only.clone()], vec![only], vec![answer]], stream);
    let reply = responses_chat(home.path(), &base, "Hi", None, stream);
    assert_eq!(reply["response"], "Now answering.");
    let requests = server.join().unwrap();
    let user = |text: String| json!([{"type":"message","role":"user","content":text}]);
    assert_eq!(requests[0]["input"], user("Hi".into()));
    let nudged = user(format!("Hi\n\n{THINKING_NUDGE}"));
    assert_eq!(requests[1]["input"], nudged);
    assert_eq!(requests[2]["input"], nudged);
}

#[test]
fn buffered_responses_keeps_reasoning_only_turns() {
    reasoning_only_roundtrip(false);
}

#[test]
fn streamed_responses_keeps_reasoning_only_turns() {
    reasoning_only_roundtrip(true);
}

fn reasoning_after_call_roundtrip(stream: bool) {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let call = json!({"type":"function_call","status":"completed","call_id":"call_o","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#});
    let after =
        json!({"type":"reasoning","id":"rs_after","encrypted_content":"blob-after","summary":[]});
    let before =
        json!({"type":"reasoning","id":"rs_before","encrypted_content":"blob-before","summary":[]});
    let done = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done."}]});
    let (base, server) = serve_responses(vec![vec![before, call, after], vec![done]], stream);
    let reply = responses_chat(home.path(), &base, "Hi", None, stream);
    assert_eq!(reply["response"], "Done.");
    let requests = server.join().unwrap();
    assert_eq!(
        requests[1]["input"],
        json!([
            {"type":"message","role":"user","content":"Hi"},
            {"type":"reasoning","encrypted_content":"blob-before","summary":[]},
            {"type":"function_call","call_id":"call_o","name":"fixture_echo","arguments":r#"{"text":"Echo result"}"#},
            {"type":"reasoning","encrypted_content":"blob-after","summary":[]},
            {"type":"function_call_output","call_id":"call_o","output":"Echo result"},
        ])
    );
}

#[test]
fn buffered_responses_replays_reasoning_after_call_by_output_index() {
    reasoning_after_call_roundtrip(false);
}

#[test]
fn streamed_responses_replays_reasoning_after_call_by_output_index() {
    reasoning_after_call_roundtrip(true);
}

#[test]
fn responses_reasoning_only_turns_fail_after_nudges_are_exhausted() {
    let home = tempfile::tempdir().unwrap();
    let only = serde_json::json!({"type":"reasoning","id":"rs_only","encrypted_content":"blob-only","summary":[]});
    let (base, server) = serve_responses(
        vec![vec![only.clone()], vec![only.clone()], vec![only]],
        false,
    );
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi", "--model", "test", "--base-url", &base])
        .args(["--api-mode", "codex_responses", "--fixture-tools", "--json"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("empty response"));
    assert_eq!(server.join().unwrap().len(), 3);
}

fn terminal_failure_stderr(stream: bool, response: serde_json::Value, event: &str) -> String {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let event = event.to_owned();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_request(&socket);
        if stream {
            let frame = serde_json::json!({"type":event,"response":response});
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {frame}\n\n").unwrap();
        } else {
            let body = response.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi", "--model", "test", "--base-url", &base])
        .args(["--api-mode", "codex_responses", "--json"]);
    if stream {
        command.arg("--stream");
    }
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(!output.status.success());
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn responses_classifies_incomplete_and_failed_terminals() {
    use serde_json::json;
    for stream in [false, true] {
        let cases = [
            (
                json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}),
                "response.incomplete",
                "truncated (incomplete: max_output_tokens)",
            ),
            (
                json!({"status":"failed","error":{"code":"server_error","message":"boom upstream"},"output":[]}),
                "response.failed",
                "response failed",
            ),
            (
                json!({"status":"cancelled","output":[]}),
                "response.completed",
                "response cancelled",
            ),
        ];
        for (body, event, expected) in cases {
            let stderr = terminal_failure_stderr(stream, body, event);
            assert!(stderr.contains(expected), "stream={stream}: {stderr}");
            assert!(!stderr.contains("boom upstream"), "{stderr}");
        }
    }
}

/// Serve one full Responses terminal object per request; streamed replies emit the message
/// text as deltas before the terminal event.
fn serve_terminals(
    replies: Vec<serde_json::Value>,
    stream: bool,
) -> (String, thread::JoinHandle<Vec<serde_json::Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for response in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            requests.push(read_request(&socket).1);
            if stream {
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                for item in response["output"].as_array().unwrap() {
                    for part in item["content"].as_array().into_iter().flatten() {
                        let delta = serde_json::json!({"type":"response.output_text.delta","delta":part["text"]});
                        write!(socket, "data: {delta}\n\n").unwrap();
                    }
                }
                let event = if response["status"] == "completed" {
                    "response.completed"
                } else {
                    "response.incomplete"
                };
                let frame = serde_json::json!({"type":event,"response":response});
                write!(socket, "data: {frame}\n\n").unwrap();
            } else {
                let body = response.to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        requests
    });
    (base, server)
}

fn terminal(status: &str, reason: Option<&str>, text: &str) -> serde_json::Value {
    let mut response = serde_json::json!({"status":status,"output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
    ]});
    if let Some(reason) = reason {
        response["incomplete_details"] = serde_json::json!({"reason":reason});
    }
    response
}

fn responses_continues_after_max_output_tokens(stream: bool) {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let cut = |text| terminal("incomplete", Some("max_output_tokens"), text);
    let (base, server) = serve_terminals(
        vec![
            cut("Hello "),
            cut("wor"),
            terminal("completed", None, "ld."),
        ],
        stream,
    );
    let reply = responses_chat(home.path(), &base, "Hi", None, stream);
    assert_eq!(reply["response"], "Hello world.");
    let requests = server.join().unwrap();
    let user = json!({"type":"message","role":"user","content":"Hi"});
    let said = |text: &str| json!({"type":"message","role":"assistant","content":text});
    assert_eq!(requests[0]["input"], json!([user]));
    assert_eq!(requests[1]["input"], json!([user, said("Hello ")]));
    assert_eq!(
        requests[2]["input"],
        json!([
            user,
            said("Hello "),
            said("wor"),
            {"type":"message","role":"user","content":THINKING_NUDGE},
        ])
    );
}

#[test]
fn buffered_responses_continues_after_max_output_tokens() {
    responses_continues_after_max_output_tokens(false);
}

#[test]
fn streamed_responses_continues_after_max_output_tokens() {
    responses_continues_after_max_output_tokens(true);
}

#[test]
fn responses_stops_continuing_after_three_attempts() {
    for stream in [false, true] {
        let cut = terminal("incomplete", Some("max_output_tokens"), "more ");
        let (base, server) = serve_terminals(vec![cut; 4], stream);
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env("HERMES_RESPONSES_API_KEY", "test-only-key")
            .arg("--state-dir")
            .arg(home.path())
            .args(["chat", "-q", "Hi", "--model", "test", "--base-url", &base])
            .args(["--api-mode", "codex_responses", "--json"]);
        if stream {
            command.arg("--stream");
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("remained incomplete after 3 continuation attempts")
        );
        assert_eq!(server.join().unwrap().len(), 4);
    }
}

#[test]
fn responses_content_filter_returns_a_policy_reply() {
    for stream in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let (base, server) = serve_terminals(
            vec![terminal(
                "incomplete",
                Some("content_filter"),
                "Cannot help",
            )],
            stream,
        );
        let reply = responses_chat(home.path(), &base, "Hi", None, stream);
        let text = reply["response"].as_str().unwrap();
        assert!(
            text.contains("safety filter refused this request"),
            "{text}"
        );
        assert!(text.ends_with("Provider said: Cannot help"), "{text}");
        assert_eq!(server.join().unwrap().len(), 1);
    }
}
