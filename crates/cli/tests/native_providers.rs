#![forbid(unsafe_code)]

//! Loopback end-to-end tests for the native provider adapters: Bedrock Converse/ConverseStream
//! (SigV4/bearer, event-stream decoding, tool round-trip), Gemini/Vertex generateContent
//! (API key/bearer, tool-call translation, SSE streaming), and Azure Foundry OpenAI/Anthropic
//! endpoint shaping (api-version, deployment, api-key/Bearer auth).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;

struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(name).then_some(value.as_str()))
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

enum Reply {
    Json {
        status: u16,
        body: Value,
    },
    Stream {
        content_type: &'static str,
        chunks: Vec<Vec<u8>>,
    },
}

fn json_reply(body: Value) -> Reply {
    Reply::Json { status: 200, body }
}

fn serve(replies: Vec<Reply>) -> (SocketAddr, JoinHandle<Vec<Seen>>) {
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
                    Err(error) => panic!("expected provider request: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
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
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().unwrap_or_default().to_owned();
            let headers: Vec<(String, String)> = lines
                .filter_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    Some((key.trim().to_owned(), value.trim().to_owned()))
                })
                .collect();
            let length = headers
                .iter()
                .find_map(|(key, value)| {
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let body = bytes[header_end..header_end + length].to_vec();
            seen.push(Seen {
                method,
                path,
                headers,
                body,
            });
            match reply {
                Reply::Json { status, body } => {
                    let body = body.to_string();
                    let reason = if status == 200 { "OK" } else { "Error" };
                    write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
                Reply::Stream {
                    content_type,
                    chunks,
                } => {
                    let length: usize = chunks.iter().map(Vec::len).sum();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    for chunk in chunks {
                        let _ = stream.write_all(&chunk);
                        let _ = stream.flush();
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }
        seen
    });
    (address, task)
}

fn hermes(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear().arg("--state-dir").arg(state);
    #[cfg(windows)]
    for name in ["SystemRoot", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn write_config(state: &Path, config: &str) {
    std::fs::write(state.join("config.yaml"), config).unwrap();
}

fn events(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn committed(output: &Output) -> Option<String> {
    events(output).into_iter().find_map(|event| {
        (event["type"] == "committed")
            .then(|| event["response"].as_str().unwrap_or_default().to_owned())
    })
}

fn usage(output: &Output) -> Value {
    events(output)
        .into_iter()
        .find(|event| event["type"] == "usage")
        .unwrap_or(Value::Null)
}

// ── AWS SigV4 verification for the test request capture ─────────────────────

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    for byte in block {
        inner.push(byte ^ 0x36);
        outer.push(byte ^ 0x5c);
    }
    inner.extend_from_slice(data);
    outer.extend_from_slice(&Sha256::digest(&inner));
    Sha256::digest(&outer).to_vec()
}

fn uri_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        let unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn verify_sigv4(seen: &Seen, secret: &str, expected_region: &str) {
    let authorization = seen.header("authorization").expect("authorization header");
    assert!(
        authorization.starts_with("AWS4-HMAC-SHA256 "),
        "{authorization}"
    );
    let fields: std::collections::BTreeMap<&str, &str> = authorization
        .trim_start_matches("AWS4-HMAC-SHA256 ")
        .split(',')
        .filter_map(|part| {
            let (key, value) = part.trim().split_once('=')?;
            Some((key, value))
        })
        .collect();
    let credential = fields["Credential"];
    let signed_headers = fields["SignedHeaders"];
    let signature = fields["Signature"];
    let scope = credential.split_once('/').unwrap().1;
    assert!(
        scope.contains(&format!("/{expected_region}/bedrock/aws4_request")),
        "{scope}"
    );
    let scope_parts: Vec<&str> = scope.split('/').collect();
    let date = scope_parts[0];
    let header_map: std::collections::BTreeMap<String, String> = seen
        .headers
        .iter()
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let canonical_headers: String = signed_headers
        .split(';')
        .map(|name| format!("{name}:{}\n", header_map[name]))
        .collect();
    let (path, query) = seen
        .path
        .split_once('?')
        .map_or((seen.path.as_str(), ""), |(path, query)| (path, query));
    let payload_hash = hex(&Sha256::digest(&seen.body));
    let canonical_request = format!(
        "POST\n{}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        uri_encode(path)
    );
    let amz_date = seen.header("x-amz-date").unwrap();
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, expected_region.as_bytes());
    let k_service = hmac(&k_region, b"bedrock");
    let k_signing = hmac(&k_service, b"aws4_request");
    let expected = hex(&hmac(&k_signing, string_to_sign.as_bytes()));
    assert_eq!(signature, expected);
}

// ── Bedrock event-stream frames ─────────────────────────────────────────────

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn bedrock_frame(kind: &str, payload: Value) -> Vec<u8> {
    let mut headers = Vec::new();
    for (key, value) in [
        (":message-type", "event"),
        (":event-type", kind),
        (":content-type", "application/json"),
    ] {
        let key = key.as_bytes();
        let value = value.as_bytes();
        headers.push(key.len() as u8);
        headers.extend_from_slice(key);
        headers.push(7);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value);
    }
    let body = serde_json::to_vec(&payload).unwrap();
    let total = 16 + headers.len() + body.len();
    let mut message = Vec::new();
    message.extend_from_slice(&(total as u32).to_be_bytes());
    message.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    let prelude = message.clone();
    message.extend_from_slice(&crc32(&prelude).to_be_bytes());
    message.extend_from_slice(&headers);
    message.extend_from_slice(&body);
    let crc = crc32(&message);
    message.extend_from_slice(&crc.to_be_bytes());
    message
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[test]
fn bedrock_converse_signs_with_sigv4_and_normalizes_usage() {
    let (address, task) = serve(vec![json_reply(json!({
        "output": {"message": {"role": "assistant", "content": [{"text": "Hello from Bedrock"}]}},
        "stopReason": "end_turn",
        "usage": {
            "inputTokens": 100,
            "outputTokens": 9,
            "cacheReadInputTokens": 20,
            "cacheWriteInputTokens": 3
        }
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: us.amazon.nova-pro-v1:0\n  base_url: http://{address}\n  region: eu-west-1\n"
        ),
    );
    let output = hermes(state.path())
        .env("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
        .env("AWS_SECRET_ACCESS_KEY", "secret-example")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, "/model/us.amazon.nova-pro-v1%3A0/converse");
    assert_eq!(seen[0].header("content-type"), Some("application/json"));
    assert!(
        seen[0]
            .header("authorization")
            .unwrap()
            .contains("Credential=AKIDEXAMPLE/")
    );
    verify_sigv4(&seen[0], "secret-example", "eu-west-1");
    let body = seen[0].json();
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["text"], "Hi");
    assert_eq!(body["inferenceConfig"]["maxTokens"], 4096);
    assert!(body.get("model").is_none());
    assert!(
        body["system"][0]["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
    assert_eq!(committed(&output).as_deref(), Some("Hello from Bedrock"));
    let usage = usage(&output);
    assert_eq!(usage["input_tokens"], 100);
    assert_eq!(usage["output_tokens"], 9);
    assert_eq!(usage["cache_read_tokens"], 20);
    assert_eq!(usage["cache_write_tokens"], 3);
}

#[test]
fn bedrock_converse_uses_configured_profile_credentials_and_session_token() {
    let (address, task) = serve(vec![json_reply(json!({
        "output": {"message": {"role": "assistant", "content": [{"text": "profile ok"}]}},
        "stopReason": "end_turn",
        "usage": {"inputTokens": 3, "outputTokens": 1}
    }))]);
    let state = tempdir().unwrap();
    let credentials = state.path().join("aws-credentials");
    std::fs::write(
        &credentials,
        "[work]\naws_access_key_id = PROFILEKEY\naws_secret_access_key = profilesecret\naws_session_token = profiletoken\n",
    )
    .unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: amazon.nova-lite-v1:0\n  base_url: http://{address}\n  credentials: {}\n  profile: work\nbedrock:\n  region: ap-southeast-2\n",
            credentials.display()
        ),
    );
    let output = hermes(state.path())
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].header("x-amz-security-token"), Some("profiletoken"));
    assert!(
        seen[0]
            .header("authorization")
            .unwrap()
            .contains("Credential=PROFILEKEY/")
    );
    verify_sigv4(&seen[0], "profilesecret", "ap-southeast-2");
    assert_eq!(committed(&output).as_deref(), Some("profile ok"));
}

#[test]
fn bedrock_converse_stream_decodes_eventstream_frames() {
    let frames = vec![
        bedrock_frame("messageStart", json!({"role": "assistant"})),
        bedrock_frame(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "Hel"}}),
        ),
        bedrock_frame(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "lo"}}),
        ),
        bedrock_frame("contentBlockStop", json!({"contentBlockIndex": 0})),
        bedrock_frame("messageStop", json!({"stopReason": "end_turn"})),
        bedrock_frame(
            "metadata",
            json!({"usage": {"inputTokens": 5, "outputTokens": 2}}),
        ),
    ];
    let (address, task) = serve(vec![Reply::Stream {
        content_type: "application/vnd.amazon.eventstream",
        chunks: frames.into_iter().map(|frame| frame.to_vec()).collect(),
    }]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: us.amazon.nova-pro-v1:0\n  base_url: http://{address}\n"
        ),
    );
    let output = hermes(state.path())
        .env("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
        .env("AWS_SECRET_ACCESS_KEY", "secret-example")
        .args(["chat", "-q", "Hi", "--stream", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/model/us.amazon.nova-pro-v1%3A0/converse-stream"
    );
    assert_eq!(committed(&output).as_deref(), Some("Hello"));
    let usage = usage(&output);
    assert_eq!(usage["input_tokens"], 5);
    assert_eq!(usage["output_tokens"], 2);
}

#[test]
fn bedrock_converse_tool_call_round_trips_into_converse_blocks() {
    let (address, task) = serve(vec![
        json_reply(json!({
            "output": {"message": {"role": "assistant", "content": [
                {"text": "Checking."},
                {"toolUse": {"toolUseId": "toolu_1", "name": "fixture_echo", "input": {"text": "hello"}}}
            ]}},
            "stopReason": "tool_use",
            "usage": {"inputTokens": 12, "outputTokens": 4}
        })),
        json_reply(json!({
            "output": {"message": {"role": "assistant", "content": [{"text": "Done"}]}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 20, "outputTokens": 3}
        })),
    ]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: us.amazon.nova-pro-v1:0\n  base_url: http://{address}\n"
        ),
    );
    let output = hermes(state.path())
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-api-key")
        .args(["chat", "-q", "Hi", "--fixture-tools", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer bedrock-api-key")
    );
    assert!(seen[0].header("x-amz-date").is_none());
    let first = seen[0].json();
    assert_eq!(
        first["toolConfig"]["tools"][0]["toolSpec"]["name"],
        "fixture_echo"
    );
    assert_eq!(
        first["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["type"],
        "object"
    );
    let second = seen[1].json();
    let messages = second["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["content"][1]["toolUse"]["toolUseId"], "toolu_1");
    assert_eq!(assistant["content"][1]["toolUse"]["name"], "fixture_echo");
    let tool_result = messages
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .find(|block| block.get("toolResult").is_some())
        .unwrap();
    assert_eq!(tool_result["toolResult"]["toolUseId"], "toolu_1");
    assert!(
        tool_result["toolResult"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
    assert_eq!(committed(&output).as_deref(), Some("Done"));
}

#[test]
fn bedrock_converse_http_and_stream_errors_fail_cleanly() {
    let (address, task) = serve(vec![Reply::Json {
        status: 403,
        body: json!({"message": "AccessDeniedException"}),
    }]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: us.amazon.nova-pro-v1:0\n  base_url: http://{address}\n"
        ),
    );
    let output = hermes(state.path())
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-api-key")
        .args(["chat", "-q", "Hi"])
        .output()
        .unwrap();
    task.join().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("403"), "{stderr}");

    let (address, task) = serve(vec![Reply::Stream {
        content_type: "application/vnd.amazon.eventstream",
        chunks: vec![bedrock_frame(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "partial"}}),
        )],
    }]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: bedrock\n  default: us.amazon.nova-pro-v1:0\n  base_url: http://{address}\n"
        ),
    );
    let output = hermes(state.path())
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-api-key")
        .args(["chat", "-q", "Hi", "--stream", "--json"])
        .output()
        .unwrap();
    task.join().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("messageStop"), "{stderr}");
}

#[test]
fn gemini_generate_content_translates_tools_and_replays_thought_signature() {
    let (address, task) = serve(vec![
        json_reply(json!({
            "candidates": [{
                "content": {"role": "model", "parts": [
                    {"text": "Calling tool"},
                    {"functionCall": {"name": "fixture_echo", "args": {"text": "hi"}},
                     "thoughtSignature": "sig-123"}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 5,
                "thoughtsTokenCount": 2,
                "cachedContentTokenCount": 20
            }
        })),
        json_reply(json!({
            "candidates": [{
                "content": {"role": "model", "parts": [{"text": "All done"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 50, "candidatesTokenCount": 3}
        })),
    ]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: gemini\n  default: gemini-3.7-flash\n  base_url: http://{address}/v1beta\n"
        ),
    );
    let output = hermes(state.path())
        .env("GOOGLE_API_KEY", "gem-key")
        .args(["chat", "-q", "Hi", "--fixture-tools", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].path,
        "/v1beta/models/gemini-3.7-flash:generateContent"
    );
    assert_eq!(seen[0].header("x-goog-api-key"), Some("gem-key"));
    assert!(seen[0].header("authorization").is_none());
    let first = seen[0].json();
    assert_eq!(first["contents"][0]["role"], "user");
    assert_eq!(first["contents"][0]["parts"][0]["text"], "Hi");
    assert!(first["systemInstruction"]["parts"][0]["text"].is_string());
    let declaration = &first["tools"][0]["functionDeclarations"][0];
    assert_eq!(declaration["name"], "fixture_echo");
    assert_eq!(declaration["parametersJsonSchema"]["type"], "object");
    assert_eq!(first["generationConfig"]["maxOutputTokens"], 65535);
    let second = seen[1].json();
    let contents = second["contents"].as_array().unwrap();
    let model_turn = contents
        .iter()
        .rev()
        .find(|content| content["role"] == "model")
        .unwrap();
    let function_call = model_turn["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part.get("functionCall").is_some())
        .unwrap();
    assert_eq!(function_call["functionCall"]["name"], "fixture_echo");
    assert_eq!(function_call["functionCall"]["args"]["text"], "hi");
    assert_eq!(function_call["thoughtSignature"], "sig-123");
    let user_turn = contents
        .iter()
        .rev()
        .find(|content| content["role"] == "user")
        .unwrap();
    let function_response = user_turn["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|part| part.get("functionResponse"))
        .unwrap();
    assert_eq!(function_response["name"], "fixture_echo");
    assert!(function_response.get("id").is_some());
    assert!(
        function_response["response"]["output"]
            .as_str()
            .unwrap()
            .contains("hi")
    );
    assert_eq!(committed(&output).as_deref(), Some("All done"));
    let first_usage = events(&output)
        .into_iter()
        .filter(|event| event["type"] == "usage")
        .next()
        .unwrap();
    assert_eq!(first_usage["input_tokens"], 80);
    assert_eq!(first_usage["output_tokens"], 7);
    assert_eq!(first_usage["cache_read_tokens"], 20);
    assert_eq!(first_usage["reasoning_tokens"], 2);
}

#[test]
fn gemini_stream_generate_content_translates_sse_and_usage() {
    let body = [
        json!({"candidates": [{"content": {"role": "model", "parts": [
            {"text": "internal thought", "thought": true},
            {"text": "Hel"}
        ]}}]}),
        json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "lo"}]},
            "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 4,
                "thoughtsTokenCount": 1, "cachedContentTokenCount": 2}}),
    ]
    .into_iter()
    .map(|frame| format!("data: {frame}\n\n").into_bytes())
    .collect();
    let (address, task) = serve(vec![Reply::Stream {
        content_type: "text/event-stream",
        chunks: body,
    }]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: gemini\n  default: gemini-3.7-flash\n  base_url: http://{address}/v1beta\n"
        ),
    );
    let output = hermes(state.path())
        .env("GEMINI_API_KEY", "gem-key")
        .args(["chat", "-q", "Hi", "--stream", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/v1beta/models/gemini-3.7-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(committed(&output).as_deref(), Some("Hello"));
    let usage = usage(&output);
    assert_eq!(usage["input_tokens"], 8);
    assert_eq!(usage["output_tokens"], 5);
    assert_eq!(usage["cache_read_tokens"], 2);
    assert_eq!(usage["reasoning_tokens"], 1);
}

#[test]
fn vertex_native_uses_bearer_auth_and_publisher_path_with_thinking_config() {
    let (address, task) = serve(vec![json_reply(json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "vertex ok"}]},
            "finishReason": "STOP"
        }],
        "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 2}
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: vertex\n  default: google/gemini-4-neon\n  base_url: http://{address}/v1beta1/projects/p/locations/global\nagent:\n  reasoning_effort: high\n"
        ),
    );
    let output = hermes(state.path())
        .env("VERTEX_ACCESS_TOKEN", "ya29.FAKE")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/v1beta1/projects/p/locations/global/publishers/google/models/gemini-4-neon:generateContent"
    );
    assert_eq!(seen[0].header("authorization"), Some("Bearer ya29.FAKE"));
    assert!(seen[0].header("x-goog-api-key").is_none());
    let body = seen[0].json();
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "xhigh"
    );
    assert_eq!(committed(&output).as_deref(), Some("vertex ok"));
}

#[test]
fn gemini_error_status_fails_without_dispatching_a_reply() {
    let (address, task) = serve(vec![Reply::Json {
        status: 401,
        body: json!({"error": {"code": 401, "message": "API key not valid", "status": "UNAUTHENTICATED"}}),
    }]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: gemini\n  default: gemini-3.7-flash\n  base_url: http://{address}/v1beta\n"
        ),
    );
    let output = hermes(state.path())
        .env("GOOGLE_API_KEY", "bad-key")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    task.join().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("401"));
    assert!(committed(&output).is_none());
}

#[test]
fn azure_foundry_chat_uses_api_key_deployment_and_api_version() {
    let (address, task) = serve(vec![json_reply(json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "azure ok"}}]
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: azure-foundry\n  default: gpt-4o\n  base_url: http://{address}/openai/v1\n  deployment: my-deploy\n  api_version: 2025-04-01-preview\n  auth_mode: api_key\n"
        ),
    );
    let output = hermes(state.path())
        .env("AZURE_FOUNDRY_API_KEY", "azure-key")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/openai/v1/chat/completions?api-version=2025-04-01-preview"
    );
    assert_eq!(seen[0].header("api-key"), Some("azure-key"));
    assert!(seen[0].header("authorization").is_none());
    assert_eq!(seen[0].json()["model"], "my-deploy");
    assert_eq!(committed(&output).as_deref(), Some("azure ok"));
}

#[test]
fn azure_foundry_legacy_deployment_path_keeps_base_url_query() {
    let (address, task) = serve(vec![json_reply(json!({
        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "legacy ok"}}]
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: azure-foundry\n  default: gpt-4o\n  base_url: http://{address}/openai?api-version=2024-10-21\n  deployment: legacy-deploy\n"
        ),
    );
    let output = hermes(state.path())
        .env("AZURE_FOUNDRY_API_KEY", "azure-key")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/openai/deployments/legacy-deploy/chat/completions?api-version=2024-10-21"
    );
    assert_eq!(seen[0].json()["model"], "legacy-deploy");
}

#[test]
fn azure_foundry_entra_upgrades_gpt5_to_responses_with_bearer_auth() {
    let (address, task) = serve(vec![json_reply(json!({
        "status": "completed",
        "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "responses ok"}]}]
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: azure-foundry\n  default: gpt-5.4\n  base_url: http://{address}/openai/v1\n  api_version: 2025-04-01-preview\n  auth_mode: entra_id\n"
        ),
    );
    let output = hermes(state.path())
        .env("AZURE_FOUNDRY_ACCESS_TOKEN", "entra-jwt")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/openai/v1/responses?api-version=2025-04-01-preview"
    );
    assert_eq!(seen[0].header("authorization"), Some("Bearer entra-jwt"));
    assert!(seen[0].header("api-key").is_none());
    assert_eq!(seen[0].json()["model"], "gpt-5.4");
    assert_eq!(committed(&output).as_deref(), Some("responses ok"));
}

#[test]
fn azure_foundry_anthropic_route_uses_bearer_auth_and_anthropic_api_version() {
    let (address, task) = serve(vec![json_reply(json!({
        "role": "assistant",
        "stop_reason": "end_turn",
        "content": [{"type": "text", "text": "claude ok"}],
        "usage": {"input_tokens": 11, "output_tokens": 2}
    }))]);
    let state = tempdir().unwrap();
    write_config(
        state.path(),
        &format!(
            "model:\n  provider: azure-foundry\n  default: claude-sonnet-4-6\n  base_url: http://{address}/anthropic\n  api_mode: anthropic_messages\n"
        ),
    );
    let output = hermes(state.path())
        .env("AZURE_FOUNDRY_API_KEY", "azure-key")
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[0].path,
        "/anthropic/v1/messages?api-version=2025-04-15"
    );
    assert_eq!(seen[0].header("authorization"), Some("Bearer azure-key"));
    assert!(seen[0].header("x-api-key").is_none());
    assert_eq!(seen[0].json()["model"], "claude-sonnet-4-6");
    assert_eq!(committed(&output).as_deref(), Some("claude ok"));
}
