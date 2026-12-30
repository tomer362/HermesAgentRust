//! A resumed imported Python session replays its stored reasoning per adapter.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

const SESSION: &str = "20260103_040506_ab12cd";

const DETAILS: &str = r#"[{"type":"thinking","thinking":"deep","signature":"sig1"},{"type":"redacted_thinking","data":"enc"},{"type":"thinking","thinking":"unsigned"}]"#;
const CALLS: &str = r#"[{"id":"call_1","type":"function","function":{"name":"fixture_echo","arguments":"{\"text\":\"Echo result\"}"}}]"#;
const CODEX: &str = r#"[{"type":"reasoning","id":"rs_1","encrypted_content":"blob","summary":[]}]"#;

type Row<'a> = (
    i64,
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
    [Option<&'a str>; 4],
);

/// A Python snapshot: a tool-calling turn with every reasoning column, a text turn with
/// `reasoning` and Responses items, and a turn with no reasoning at all.
fn snapshot(path: &Path) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, source TEXT NOT NULL, started_at REAL NOT NULL, parent_session_id TEXT, ended_at REAL);
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                 content TEXT, tool_call_id TEXT, tool_calls TEXT, tool_name TEXT,
                 reasoning TEXT, reasoning_content TEXT, reasoning_details TEXT,
                 codex_reasoning_items TEXT
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sessions(id, source, started_at) VALUES (?1, 'cli', 1.0)",
            [SESSION],
        )
        .unwrap();
    let rows: [Row; 6] = [
        (1, "user", Some("Hi"), None, None, [None; 4]),
        (
            2,
            "assistant",
            None,
            Some(CALLS),
            None,
            [Some("r one"), Some("rc one"), Some(DETAILS), None],
        ),
        (
            3,
            "tool",
            Some("Echo result"),
            None,
            Some("call_1"),
            [None; 4],
        ),
        (
            4,
            "assistant",
            Some("Done."),
            None,
            None,
            [Some("plain only"), None, None, Some(CODEX)],
        ),
        (5, "user", Some("More"), None, None, [None; 4]),
        (6, "assistant", Some("Fine."), None, None, [None; 4]),
    ];
    for (id, role, content, calls, call_id, [reasoning, rc, details, codex]) in rows {
        connection
            .execute(
                "INSERT INTO messages(id, session_id, role, content, tool_calls, tool_call_id, tool_name, \
                 reasoning, reasoning_content, reasoning_details, codex_reasoning_items) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    SESSION,
                    role,
                    content,
                    calls,
                    call_id,
                    call_id.map(|_| "fixture_echo"),
                    reasoning,
                    rc,
                    details,
                    codex
                ],
            )
            .unwrap();
    }
}

/// Same snapshot with stored protocol sidecars on the tool-calling turn and the text turn.
fn snapshot_with_sidecars(path: &Path) {
    snapshot(path);
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN codex_message_items TEXT;
             ALTER TABLE messages ADD COLUMN anthropic_content_blocks TEXT;",
        )
        .unwrap();
    let ordered = json!([
        {"type":"thinking","thinking":"ordered","signature":"sig-ordered"},
        {"type":"tool_use","id":"call_1","name":"fixture_echo","input":{"text":"RAW"}},
        {"type":"text","text":"Between"}
    ])
    .to_string();
    let message_items = json!([{
        "id":"msg_1","type":"message","role":"assistant","phase":"final_answer",
        "status":"completed","content":[{"type":"output_text","text":"Exact done."}]
    }])
    .to_string();
    connection
        .execute(
            "UPDATE messages SET anthropic_content_blocks = ?1 WHERE id = 2",
            [ordered],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE messages SET codex_message_items = ?1 WHERE id = 4",
            [message_items],
        )
        .unwrap();
}

/// A snapshot whose first tool-calling turn was minted by a foreign Bedrock model (GPT issuer
/// stamp) and whose final text turn was minted by Claude on Bedrock.
fn snapshot_with_bedrock_issuers(path: &Path) {
    snapshot(path);
    let connection = Connection::open(path).unwrap();
    let foreign = r#"[{"type":"thinking","thinking":"gpt deep","signature":"gpt-sig"},{"type":"redacted_thinking","data":"R1BGT1JFT0lHTg=="},{"type":"bedrock.native_assistant","model":"us.openai.gpt-6.1-sol"}]"#;
    let claude = r#"[{"type":"thinking","thinking":"claude chain","signature":"claude-sig"},{"type":"bedrock.native_assistant","model":"us.anthropic.claude-opus-4-8-v1:0"}]"#;
    connection
        .execute(
            "UPDATE messages SET reasoning_details = ?1 WHERE id = 2",
            [foreign],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE messages SET reasoning_details = ?1 WHERE id = 4",
            [claude],
        )
        .unwrap();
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
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    serde_json::from_slice(&request).unwrap()
}

/// Import the snapshot, resume it against a loopback server, and return the one request.
fn resumed_request(api_mode: &str, model: &str, path: &str, reply: Value) -> Value {
    resumed_request_with(snapshot, api_mode, model, path, reply)
}

fn resumed_request_with(
    make_snapshot: fn(&Path),
    api_mode: &str,
    model: &str,
    path: &str,
    reply: Value,
) -> Value {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("python.sqlite3");
    make_snapshot(&source);
    let state = home.path().join("state");
    let imported = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args(["import-session", "--source"])
        .arg(&source)
        .args(["--session", SESSION])
        .output()
        .unwrap();
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );

    // No default chat toolsets, so the request carries only the imported transcript.
    std::fs::write(state.join("config.yaml"), "platform_toolsets:\n  cli: []\n").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}{path}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let request = read_request(&socket);
        let body = reply.to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        request
    });
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "test-only-key")
        .env("HERMES_ANTHROPIC_MESSAGES_API_KEY", "test-only-key")
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-api-key")
        .env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--state-dir")
        .arg(&state)
        .args(["chat", "-q", "Again", "--resume", SESSION])
        .args(["--model", model, "--base-url", &base])
        .args(["--api-mode", api_mode, "--fixture-tools", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap()
}

fn chat_reply() -> Value {
    json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})
}

fn anthropic_reply() -> Value {
    json!({"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"ok"}]})
}

fn call() -> Value {
    json!([{"id":"call_1","type":"function","function":{"name":"fixture_echo","arguments":"{\"text\":\"Echo result\"}"}}])
}

#[test]
fn chat_completions_replays_imported_reasoning_on_local_carriers() {
    let request = resumed_request("chat_completions", "local-model", "/v1", chat_reply());
    assert_eq!(
        request["messages"],
        json!([
            {"role":"system","content": format!("{}\n\nModel: local-model\nPlatform: cli", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role":"user","content":"Hi"},
            {"role":"assistant","content":null,"tool_calls":call(),
             "reasoning_content":"rc one","reasoning":"rc one"},
            {"role":"tool","tool_call_id":"call_1","content":"Echo result"},
            {"role":"assistant","content":"Done.",
             "reasoning_content":"plain only","reasoning":"plain only"},
            {"role":"user","content":"More"},
            {"role":"assistant","content":"Fine."},
            {"role":"user","content":"Again"},
        ])
    );
}

#[test]
fn chat_completions_pads_must_echo_routes() {
    let request = resumed_request("chat_completions", "deepseek-chat", "/v1", chat_reply());
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages[2]["reasoning_content"], "rc one");
    assert_eq!(messages[4]["reasoning_content"], "plain only");
    // A turn that stored no reasoning is padded with a space, never "".
    assert_eq!(messages[6]["reasoning_content"], " ");
    assert!(messages[6].get("reasoning").is_none());
}

#[test]
fn anthropic_kimi_route_replays_stored_thinking_blocks_as_is() {
    let request = resumed_request("anthropic_messages", "kimi-k2", "", anthropic_reply());
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(
        messages[1],
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"deep","signature":"sig1"},
            {"type":"redacted_thinking","data":"enc"},
            {"type":"thinking","thinking":"unsigned"},
            {"type":"tool_use","id":"call_1","name":"fixture_echo","input":{"text":"Echo result"}},
        ]})
    );
    // `reasoning` alone is not replayed on a route that does not pad.
    assert_eq!(
        messages[3],
        json!({"role":"assistant","content":[{"type":"text","text":"Done."}]})
    );
}

#[test]
fn anthropic_deepseek_route_drops_signed_blocks_and_pads_with_reasoning() {
    let request = resumed_request(
        "anthropic_messages",
        "deepseek-v4-pro",
        "",
        anthropic_reply(),
    );
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(
        messages[1]["content"],
        json!([
            {"type":"thinking","thinking":"unsigned"},
            {"type":"tool_use","id":"call_1","name":"fixture_echo","input":{"text":"Echo result"}},
        ])
    );
    assert_eq!(
        messages[3]["content"],
        json!([
            {"type":"thinking","thinking":"plain only"},
            {"type":"text","text":"Done."},
        ])
    );
    assert_eq!(
        messages[5]["content"],
        json!([
            {"type":"thinking","thinking":" "},
            {"type":"text","text":"Fine."},
        ])
    );
}

#[test]
fn anthropic_third_party_relay_strips_thinking() {
    let request = resumed_request(
        "anthropic_messages",
        "claude-sonnet-4-6",
        "",
        anthropic_reply(),
    );
    let messages = request["messages"].as_array().unwrap();
    let content = messages[1]["content"].as_array().unwrap();
    assert!(
        content
            .iter()
            .all(|block| block["type"] == "tool_use" || block["type"] == "text"),
        "{content:?}"
    );
    assert!(
        content
            .iter()
            .any(|block| block["type"] == "tool_use" && block["id"] == "call_1")
    );
}

#[test]
fn responses_replays_imported_encrypted_reasoning_items() {
    let request = resumed_request(
        "codex_responses",
        "test",
        "/v1",
        json!({"status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}
        ]}),
    );
    assert_eq!(
        request["input"],
        json!([
            {"type":"message","role":"user","content":"Hi"},
            {"type":"function_call","call_id":"call_1","name":"fixture_echo","arguments":"{\"text\":\"Echo result\"}"},
            {"type":"function_call_output","call_id":"call_1","output":"Echo result"},
            {"type":"reasoning","encrypted_content":"blob","summary":[]},
            {"type":"message","role":"assistant","content":"Done."},
            {"type":"message","role":"user","content":"More"},
            {"type":"message","role":"assistant","content":"Fine."},
            {"type":"message","role":"user","content":"Again"},
        ])
    );
}

#[test]
fn anthropic_ordered_sidecar_replays_stored_block_order() {
    let request = resumed_request_with(
        snapshot_with_sidecars,
        "anthropic_messages",
        "kimi-k2",
        "",
        anthropic_reply(),
    );
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(
        messages[1],
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"ordered","signature":"sig-ordered"},
            {"type":"tool_use","id":"call_1","name":"fixture_echo","input":{"text":"Echo result"}},
            {"type":"text","text":"Between"},
        ]})
    );
}

#[test]
fn responses_replays_imported_codex_message_items_sidecar() {
    let request = resumed_request_with(
        snapshot_with_sidecars,
        "codex_responses",
        "test",
        "/v1",
        json!({"status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}
        ]}),
    );
    assert_eq!(
        request["input"],
        json!([
            {"type":"message","role":"user","content":"Hi"},
            {"type":"function_call","call_id":"call_1","name":"fixture_echo","arguments":"{\"text\":\"Echo result\"}"},
            {"type":"function_call_output","call_id":"call_1","output":"Echo result"},
            {"type":"reasoning","encrypted_content":"blob","summary":[]},
            {"type":"message","role":"assistant","status":"completed",
             "content":[{"type":"output_text","text":"Exact done."}],"phase":"final_answer"},
            {"type":"message","role":"user","content":"More"},
            {"type":"message","role":"assistant","content":"Fine."},
            {"type":"message","role":"user","content":"Again"},
        ])
    );
}

#[test]
fn bedrock_converse_replays_imported_issuer_stamped_reasoning_by_issuer() {
    let request = resumed_request_with(
        snapshot_with_bedrock_issuers,
        "bedrock_converse",
        "global.anthropic.claude-opus-5-5",
        "",
        json!({
            "output": {"message": {"role": "assistant", "content": [{"text": "ok"}]}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 1, "outputTokens": 1}
        }),
    );
    let rendered = request.to_string();
    assert!(!rendered.contains("gpt deep"), "{rendered}");
    assert!(!rendered.contains("gpt-sig"), "{rendered}");
    assert!(!rendered.contains("R1BGT1JFT0lHTg"), "{rendered}");
    assert!(rendered.contains("claude chain"), "{rendered}");
    assert!(rendered.contains("claude-sig"), "{rendered}");
    let messages = request["messages"].as_array().unwrap();
    let stamped = messages
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert!(
        stamped["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["toolUse"].is_object()),
        "{stamped}"
    );
}
