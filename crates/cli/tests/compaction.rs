#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

fn run(root: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(arguments)
        .output()
        .expect("launch CLI")
}

fn text(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).expect("UTF-8 output")
}

fn fixture(root: &Path, steps: Value) -> String {
    let path = root.join("replies.json");
    std::fs::write(&path, steps.to_string()).expect("write fixture");
    path.to_str().expect("UTF-8 path").to_owned()
}

fn chat(root: &Path, session: Option<&str>, query: &str, steps: Value) -> Value {
    let config = fixture(root, steps);
    let mut arguments = vec!["chat", "-q", query, "--fixture", &config, "--json"];
    if let Some(session) = session {
        arguments.extend(["--resume", session]);
    }
    let output = run(root, &arguments);
    let events: Vec<Value> = text(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    events.last().unwrap().clone()
}

fn reply(text: &str) -> Value {
    json!({"reply": {"type": "text", "chunks": [text]}})
}

fn query(index: usize) -> String {
    format!(
        "question {index}: {}",
        "lorem ipsum dolor sit amet ".repeat(85)
    )
}

#[test]
fn long_session_is_summarized_and_resumes_from_the_compacted_history() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    // A 4,000 token window triggers compaction at 3,400 estimated tokens.
    std::fs::write(
        root.join("state/config.yaml"),
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1}\n",
    )
    .unwrap();

    let first = chat(root, None, &query(0), json!([reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    for index in 1..5 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([reply(&format!("answer {index}"))]),
        );
    }
    let before = text(&run(root, &["transcript", &session])).to_owned();

    // The sixth request crosses the trigger: the summary step must come first.
    chat(
        root,
        Some(&session),
        &query(5),
        json!([{"summary": "## Historical Task Snapshot\nStale task\n\n## Goal\nSCRIPTED SUMMARY"}, reply("answer 5")]),
    );
    let after: Vec<Value> =
        serde_json::from_str(text(&run(root, &["transcript", &session]))).unwrap();
    let earlier: Vec<Value> = serde_json::from_str(&before).unwrap();
    assert_eq!(
        &after[..earlier.len()],
        &earlier[..],
        "stored rows are kept"
    );
    assert_eq!(after.len(), earlier.len() + 2);

    // Resume: the model reads the saved compaction, not the full transcript, and does not
    // summarize again.
    let connection = rusqlite::Connection::open(root.join("state/sessions.sqlite3")).unwrap();
    let (covered, payload): (i64, String) = connection
        .query_row(
            "SELECT covered, payload FROM compactions WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(covered as usize, earlier.len() + 1);
    let saved: Vec<Value> = serde_json::from_str(&payload).unwrap();
    assert!(saved.len() < earlier.len() + 1);
    assert!(payload.contains("SCRIPTED SUMMARY"));
    let mut expected = saved;
    expected.push(json!({"role": "assistant", "content": "answer 5"}));
    expected.push(json!({"role": "user", "content": "short follow-up"}));
    chat(
        root,
        Some(&session),
        "short follow-up",
        json!([{"expected_messages": expected, "reply": {"type": "text", "chunks": ["ok"]}}]),
    );
}

#[test]
fn compaction_rebuilds_the_stored_system_prompt_from_the_current_persona_and_memory() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    let state = root.join("state");
    std::fs::create_dir_all(state.join("memories")).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1}\n",
    )
    .unwrap();
    std::fs::write(state.join("SOUL.md"), "PERSONA_ONE\n").unwrap();
    std::fs::write(state.join("memories/MEMORY.md"), "Fact A").unwrap();

    let first = chat(root, None, &query(0), json!([reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    let stored = |session: &str| -> String {
        rusqlite::Connection::open(state.join("sessions.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT system_prompt FROM session_metadata WHERE session_id = ?1",
                [session],
                |row| row.get(0),
            )
            .unwrap()
    };
    let original = stored(&session);
    assert!(original.starts_with("PERSONA_ONE") && original.contains("Fact A"));
    for index in 1..5 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([reply(&format!("answer {index}"))]),
        );
    }
    // Edits never reach an uncompacted session.
    std::fs::write(state.join("SOUL.md"), "PERSONA_TWO\n").unwrap();
    std::fs::write(state.join("memories/MEMORY.md"), "Fact B").unwrap();
    assert_eq!(stored(&session), original);

    chat(
        root,
        Some(&session),
        &query(5),
        json!([{"summary": "## Goal\nSCRIPTED SUMMARY"}, reply("answer 5")]),
    );
    let rebuilt = stored(&session);
    assert!(rebuilt.starts_with("PERSONA_TWO"), "{rebuilt}");
    assert!(rebuilt.contains("Fact B") && !rebuilt.contains("Fact A"));
}

#[test]
fn disabled_compression_sends_the_full_history() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/config.yaml"),
        "model: {context_length: 4000}\ncompression: {enabled: false, protect_first_n: 1}\n",
    )
    .unwrap();
    let first = chat(root, None, &query(0), json!([reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    for index in 1..6 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([reply(&format!("answer {index}"))]),
        );
    }
    let rows: Vec<Value> =
        serde_json::from_str(text(&run(root, &["transcript", &session]))).unwrap();
    assert_eq!(rows.len(), 12);
}

fn read_request(socket: &std::net::TcpStream) -> Value {
    read_request_with_auth(socket).0
}

/// The request body and its `Authorization` header.
fn read_request_with_auth(socket: &std::net::TcpStream) -> (Value, Option<String>) {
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
    let authorization = headers.iter().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    (serde_json::from_slice(&body).unwrap(), authorization)
}

/// Seed a session past the compaction trigger with the fixture model, then resume it against
/// a loopback endpoint in `mode`. The first request must be the tool-less summary call.
fn native_summary(mode: &str, key_name: &str, summary: Value, reply: Value) -> Vec<Value> {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/config.yaml"),
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1}\n",
    )
    .unwrap();
    let first = chat(root, None, &query(0), json!([self::reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    for index in 1..5 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([self::reply("answer")]),
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for body in [summary, reply] {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            requests.push(read_request(&socket));
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    // A cleared environment must still carry what Windows needs to start the process.
    command.env_clear().env(key_name, "loopback-key");
    for name in ["SystemRoot", "WINDIR", "PATH"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command
        .arg("--state-dir")
        .arg(root.join("state"))
        .args([
            "chat",
            "-q",
            &query(5),
            "--resume",
            &session,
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
    let requests = server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    requests
}

#[test]
fn anthropic_messages_summary_request_has_system_no_tools_and_the_output_limit() {
    let requests = native_summary(
        "anthropic_messages",
        "HERMES_ANTHROPIC_MESSAGES_API_KEY",
        json!({"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"## Historical Task Snapshot\nStale task\n\n## Goal\nNATIVE ANTHROPIC SUMMARY"}]}),
        json!({"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}),
    );
    let summary = &requests[0];
    assert!(
        summary["system"]
            .as_str()
            .unwrap()
            .contains("summarization agent")
    );
    assert_eq!(summary["max_tokens"], 128000);
    assert!(summary.get("tools").is_none() && summary.get("stream").is_none());
    assert_eq!(summary["messages"][0]["role"], "user");
    let last = summary["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .starts_with("TURNS TO SUMMARIZE:")
    );
    let next = requests[1]["messages"].to_string();
    assert!(next.contains("NATIVE ANTHROPIC SUMMARY"), "{next}");
}

#[test]
fn responses_summary_request_has_instructions_store_false_and_no_tools() {
    let requests = native_summary(
        "codex_responses",
        "HERMES_RESPONSES_API_KEY",
        json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"## Historical Task Snapshot\nStale task\n\n## Goal\nNATIVE RESPONSES SUMMARY"}]}]}),
        json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}]}),
    );
    let summary = &requests[0];
    assert!(
        summary["instructions"]
            .as_str()
            .unwrap()
            .contains("summarization agent")
    );
    assert_eq!(summary["store"], false);
    for field in [
        "tools",
        "include",
        "reasoning",
        "stream",
        "max_output_tokens",
    ] {
        assert!(summary.get(field).is_none(), "{field}");
    }
    assert_eq!(summary["input"][0]["role"], "user");
    let last = summary["input"].as_array().unwrap().last().unwrap();
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .starts_with("TURNS TO SUMMARIZE:")
    );
    let next = requests[1]["input"].to_string();
    assert!(next.contains("NATIVE RESPONSES SUMMARY"), "{next}");
}

/// Seed a session past the trigger with the fixture model, then resume it against a loopback
/// Chat Completions endpoint that answers `responses` (status, body) in order. The profile
/// config points at the endpoint, so `extra_config` (for example `auxiliary.compression`)
/// applies. Returns the request bodies, the state directory's session id and its root.
fn scripted_endpoint(
    extra_config: &str,
    responses: Vec<(u16, Value)>,
) -> (Vec<Value>, String, TempDir) {
    let (requests, _, session, directory) =
        scripted_with_aux(extra_config, "", responses, Vec::new());
    (requests, session, directory)
}

/// What an auxiliary loopback endpoint received: the body and the `Authorization` header.
type AuxRequests = Vec<(Value, Option<String>)>;

/// `scripted_endpoint` with a second loopback endpoint, spliced into `extra_config` at
/// `{AUX}`, that answers `aux_responses` in order.
fn scripted_with_aux(
    extra_config: &str,
    dotenv: &str,
    responses: Vec<(u16, Value)>,
    aux_responses: Vec<(u16, Value)>,
) -> (Vec<Value>, AuxRequests, String, TempDir) {
    scripted_with_aux_state(extra_config, dotenv, None, responses, aux_responses)
}

fn scripted_with_aux_state(
    extra_config: &str,
    dotenv: &str,
    auth_json: Option<&str>,
    responses: Vec<(u16, Value)>,
    aux_responses: Vec<(u16, Value)>,
) -> (Vec<Value>, AuxRequests, String, TempDir) {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/config.yaml"),
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1}\n",
    )
    .unwrap();
    let first = chat(root, None, &query(0), json!([self::reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    for index in 1..5 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([self::reply("answer")]),
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let aux_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let aux_base = format!("http://{}/v1", aux_listener.local_addr().unwrap());
    let extra_config = extra_config.replace("{AUX}", &aux_base);
    std::fs::write(root.join("state/.env"), dotenv).unwrap();
    if let Some(auth_json) = auth_json {
        std::fs::write(
            root.join("state/auth.json"),
            auth_json.replace("{AUX}", &aux_base),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("state/config.yaml"),
        format!(
            "model: {{default: main-model, base_url: '{base}', context_length: 4000}}\ncompression: {{protect_first_n: 1}}\n{extra_config}"
        ),
    )
    .unwrap();
    let count = responses.len();
    let aux_count = aux_responses.len();
    let aux_server = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in aux_responses {
            let (mut socket, _) = aux_listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            requests.push(read_request_with_auth(&socket));
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            requests.push(read_request(&socket));
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_clear()
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "loopback-key");
    for name in ["SystemRoot", "WINDIR", "PATH"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["chat", "-q", &query(5), "--resume", &session, "--json"])
        .output()
        .unwrap();
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), count);
    let aux_requests = aux_server.join().unwrap();
    assert_eq!(aux_requests.len(), aux_count);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (requests, aux_requests, session, directory)
}

fn completion(content: &str, finish: &str) -> Value {
    json!({
        "choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": finish}],
        "usage": {"prompt_tokens": 1200, "completion_tokens": 30}
    })
}

#[test]
fn interactive_manual_compress_preview_then_apply_uses_fixture_model_and_persists_compaction() {
    use std::process::Stdio;

    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(
        root.join("state/config.yaml"),
        "model: {context_length: 100000}\ncompression: {protect_first_n: 0, protect_last_n: 1}\n",
    )
    .unwrap();
    let big = format!("assistant reply {}", "a".repeat(8_000));
    let steps = json!([
        reply(&big),
        reply(&big),
        reply(&big),
        {"summary": "## Historical Task Snapshot\nNone. This session contains no user-authored turns.\n\n## Goal\nSCRIPTED MANUAL SUMMARY"}
    ]);
    let fixture = root.join("interactive.json");
    std::fs::write(&fixture, steps.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["chat", "--fixture"])
        .arg(&fixture)
        .args(["--toolset", "todo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.as_mut().unwrap();
    stdin
        .write_all(
            b"first question\nsecond question\nthird question\n/compress --preview\n/compress\n",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("Preview — no changes made."), "{stdout}");
    assert!(stdout.contains("Would compress"), "{stdout}");
    assert!(stdout.contains("Compressed:"), "out={stdout}\nerr={stderr}");
    let session = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Session "))
        .expect("session id on stderr")
        .to_owned();
    let connection = rusqlite::Connection::open(root.join("state/sessions.sqlite3")).unwrap();
    let (covered, payload): (i64, String) = connection
        .query_row(
            "SELECT covered, payload FROM compactions WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(covered, 6);
    assert!(payload.contains("SCRIPTED MANUAL SUMMARY"), "{payload}");
    // Stored rows are kept; the compaction only changes the model's view.
    let transcript_output = run(root, &["transcript", &session]);
    let messages: Vec<Value> = serde_json::from_str(text(&transcript_output)).unwrap();
    assert_eq!(messages.len(), 6);
    let guard: String = connection
        .query_row(
            "SELECT payload FROM compaction_guards WHERE session_id = ?1",
            [&session],
            |row| row.get(0),
        )
        .unwrap();
    assert!(guard.contains("\"verify_pending\":true"), "{guard}");
    assert!(guard.contains("\"cooldown_until\":0.0"), "{guard}");
}

#[test]
fn a_failed_summary_model_is_retried_once_on_the_main_model() {
    let summary = "## Historical Task Snapshot\nStale task\n\n## Goal\nMAIN MODEL SUMMARY";
    let (requests, _, _directory) = scripted_endpoint(
        "auxiliary: {compression: {provider: auto, model: cheap-summarizer}}\n",
        vec![
            (500, json!({"error": "aux down"})),
            (200, completion(summary, "stop")),
            (200, completion("done", "stop")),
        ],
    );
    assert_eq!(requests[0]["model"], "cheap-summarizer");
    assert_eq!(requests[1]["model"], "main-model");
    assert_eq!(requests[0]["messages"], requests[1]["messages"]);
    assert_eq!(requests[2]["model"], "main-model");
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("MAIN MODEL SUMMARY")
    );
}

#[test]
fn a_status_error_without_a_summary_model_is_not_retried_and_access_errors_keep_the_history() {
    let (requests, session, directory) = scripted_endpoint(
        "",
        vec![
            (401, json!({"error": "bad key"})),
            (200, completion("done", "stop")),
        ],
    );
    assert_eq!(requests[0]["model"], "main-model");
    assert!(
        !requests[1]["messages"]
            .to_string()
            .contains("REFERENCE ONLY")
    );
    let connection =
        rusqlite::Connection::open(directory.path().join("state/sessions.sqlite3")).unwrap();
    let compactions: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM compactions WHERE session_id = ?1",
            [&session],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(compactions, 0);
    let payload: String = connection
        .query_row(
            "SELECT payload FROM compaction_guards WHERE session_id = ?1",
            [&session],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload.contains("HTTP status 401"), "{payload}");
}

#[test]
fn a_truncated_summary_response_still_records_its_usage_and_keeps_the_history() {
    let (requests, session, directory) = scripted_endpoint(
        "",
        vec![
            (200, completion("partial", "length")),
            (200, completion("done", "stop")),
        ],
    );
    assert!(
        !requests[1]["messages"]
            .to_string()
            .contains("REFERENCE ONLY")
    );
    let connection =
        rusqlite::Connection::open(directory.path().join("state/sessions.sqlite3")).unwrap();
    let (calls, input): (i64, i64) = connection
        .query_row(
            "SELECT api_call_count, input_tokens FROM session_model_usage \
             WHERE session_id = ?1 AND task = 'compression'",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((calls, input), (1, 1200));
}

const AUX_SUMMARY: &str =
    "## Historical Task Snapshot\nStale task\n\n## Goal\nAUX ENDPOINT SUMMARY";

#[test]
fn the_summary_goes_to_the_auxiliary_endpoint_with_its_own_key_and_usage_is_billed_there() {
    let (requests, aux, session, directory) = scripted_with_aux(
        "auxiliary: {compression: {model: aux-model, base_url: '{AUX}', api_key: aux-secret}}\n",
        "",
        vec![(200, completion("done", "stop"))],
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    assert_eq!(aux.len(), 1);
    assert_eq!(aux[0].0["model"], "aux-model");
    assert_eq!(aux[0].1.as_deref(), Some("Bearer aux-secret"));
    assert!(
        aux[0].0["messages"]
            .to_string()
            .contains("TURNS TO SUMMARIZE")
    );
    // The main endpoint only sees the continued turn, with the auxiliary summary in history.
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["model"], "main-model");
    assert!(
        requests[0]["messages"]
            .to_string()
            .contains("AUX ENDPOINT SUMMARY")
    );
    let connection =
        rusqlite::Connection::open(directory.path().join("state/sessions.sqlite3")).unwrap();
    let (model, provider, base_url, input): (String, String, String, i64) = connection
        .query_row(
            "SELECT model, billing_provider, billing_base_url, input_tokens FROM session_model_usage \
             WHERE session_id = ?1 AND task = 'compression'",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(model, "aux-model");
    assert_eq!(provider, "custom");
    assert!(base_url.starts_with("http://127.0.0.1:"), "{base_url}");
    assert_eq!(input, 1200);
}

#[test]
fn a_failed_auxiliary_endpoint_is_retried_on_the_main_model_with_the_main_key() {
    let (requests, aux, _, _directory) = scripted_with_aux(
        "auxiliary: {compression: {provider: custom, base_url: '{AUX}', api_key: aux-secret}}\n",
        "",
        vec![
            (200, completion(AUX_SUMMARY, "stop")),
            (200, completion("done", "stop")),
        ],
        vec![(500, json!({"error": "aux down"}))],
    );
    assert_eq!(aux.len(), 1);
    // No auxiliary model named: the route keeps the main model's name.
    assert_eq!(aux[0].0["model"], "main-model");
    assert_eq!(requests[0]["model"], "main-model");
    assert_eq!(requests[0]["messages"], aux[0].0["messages"]);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("AUX ENDPOINT SUMMARY")
    );
}

#[test]
fn an_unresolvable_auxiliary_provider_keeps_summaries_on_the_main_model() {
    let (requests, aux, _, _directory) = scripted_with_aux(
        "auxiliary: {compression: {provider: no-such-provider, model: cheap}}\n",
        "",
        vec![
            (200, completion(AUX_SUMMARY, "stop")),
            (200, completion("done", "stop")),
        ],
        Vec::new(),
    );
    assert!(aux.is_empty());
    assert_eq!(requests[0]["model"], "main-model");
}

#[test]
fn a_key_env_value_that_only_the_profile_dotenv_defines_authenticates_the_auxiliary_call() {
    let (_, aux, _, _directory) = scripted_with_aux(
        "auxiliary: {compression: {model: aux-model, base_url: '{AUX}', key_env: AUX_ONLY_KEY}}\n",
        "AUX_ONLY_KEY=dotenv-secret\n",
        vec![(200, completion("done", "stop"))],
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    assert_eq!(aux[0].1.as_deref(), Some("Bearer dotenv-secret"));
}

#[test]
fn auxiliary_compression_provider_leases_its_credential_pool() {
    let (_, aux, _, _directory) = scripted_with_aux_state(
        "auxiliary: {compression: {provider: openrouter, model: aux-model}}\n",
        "",
        Some(
            r#"{"credential_pool": {"openrouter": [{
                "id": "pool-key", "label": "primary", "auth_type": "api_key",
                "priority": 0, "source": "manual", "access_token": "pooled-aux-key",
                "base_url": "{AUX}"
            }]}}"#,
        ),
        vec![(200, completion("done", "stop"))],
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    assert_eq!(aux.len(), 1);
    assert_eq!(aux[0].0["model"], "aux-model");
    assert_eq!(aux[0].1.as_deref(), Some("Bearer pooled-aux-key"));
}

#[test]
fn auxiliary_compression_provider_reads_oauth_auth_state() {
    let (_, aux, _, _directory) = scripted_with_aux_state(
        "auxiliary: {compression: {provider: nous, model: nous-model}}\n",
        "",
        Some(
            r#"{"providers": {"nous": {
                "access_token": "nous-aux-token",
                "inference_base_url": "{AUX}"
            }}}"#,
        ),
        vec![(200, completion("done", "stop"))],
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    assert_eq!(aux.len(), 1);
    assert_eq!(aux[0].0["model"], "nous-model");
    assert_eq!(aux[0].1.as_deref(), Some("Bearer nous-aux-token"));
}

#[test]
fn auxiliary_named_custom_provider_runs_key_cmd() {
    let (_, aux, _, _directory) = scripted_with_aux_state(
        "auxiliary:\n  compression:\n    provider: box\n    model: box-model\ncustom_providers:\n  - name: box\n    base_url: '{AUX}'\n    key_cmd: \"echo aux-minted-token\"\n",
        "",
        None,
        vec![(200, completion("done", "stop"))],
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    assert_eq!(aux.len(), 1);
    assert_eq!(aux[0].0["model"], "box-model");
    assert_eq!(aux[0].1.as_deref(), Some("Bearer aux-minted-token"));
}

fn spawn_scripted_aux(
    listener: std::net::TcpListener,
    responses: Vec<(u16, Value)>,
) -> thread::JoinHandle<AuxRequests> {
    thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            requests.push(read_request_with_auth(&socket));
            let body = body.to_string();
            write!(
                socket,
                "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    })
}

#[test]
fn compression_fallback_chain_and_task_max_tokens_reach_the_wire() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1}\n",
    )
    .unwrap();
    let first = chat(root, None, &query(0), json!([self::reply("answer 0")]));
    let session = first["session_id"].as_str().unwrap().to_owned();
    for index in 1..5 {
        chat(
            root,
            Some(&session),
            &query(index),
            json!([self::reply("answer")]),
        );
    }
    let main_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let main_base = format!("http://{}/v1", main_listener.local_addr().unwrap());
    let aux_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let aux_base = format!("http://{}/v1", aux_listener.local_addr().unwrap());
    let backup_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let backup_base = format!("http://{}/v1", backup_listener.local_addr().unwrap());
    std::fs::write(
        state.join("config.yaml"),
        format!(
            "model: {{default: main-model, base_url: '{main_base}', context_length: 4000}}\ncompression: {{protect_first_n: 1}}\nauxiliary:\n  transient_retries: 0\n  compression:\n    provider: custom\n    model: aux-model\n    base_url: '{aux_base}'\n    api_key: aux-secret\n    timeout: 70\n    max_tokens: 77\n    fallback_chain:\n      - provider: custom\n        model: backup-model\n        base_url: '{backup_base}'\n        api_key: backup-secret\n        timeout: 7\n"
        ),
    )
    .unwrap();
    let aux_server = spawn_scripted_aux(aux_listener, vec![(500, json!({"error": "aux down"}))]);
    let backup_server = spawn_scripted_aux(
        backup_listener,
        vec![(200, completion(AUX_SUMMARY, "stop"))],
    );
    let main_server = spawn_scripted_aux(main_listener, vec![(200, completion("done", "stop"))]);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_clear()
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "loopback-key");
    for name in ["SystemRoot", "WINDIR", "PATH"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = command
        .arg("--state-dir")
        .arg(&state)
        .args(["chat", "-q", &query(5), "--resume", &session, "--json"])
        .output()
        .unwrap();
    let main_requests = main_server.join().unwrap();
    let aux_requests = aux_server.join().unwrap();
    let backup_requests = backup_server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(main_requests.len(), 1);
    assert_eq!(aux_requests.len(), 1);
    let (aux_body, aux_auth) = &aux_requests[0];
    assert_eq!(aux_body["model"], "aux-model");
    assert_eq!(aux_body["max_tokens"], 77);
    assert_eq!(aux_auth.as_deref(), Some("Bearer aux-secret"));
    assert_eq!(backup_requests.len(), 1);
    let (backup_body, backup_auth) = &backup_requests[0];
    assert_eq!(backup_body["model"], "backup-model");
    assert_eq!(backup_body["max_tokens"], 77);
    assert_eq!(backup_auth.as_deref(), Some("Bearer backup-secret"));
    assert!(
        main_requests[0].0["messages"]
            .to_string()
            .contains("AUX ENDPOINT SUMMARY")
    );
    let connection = rusqlite::Connection::open(state.join("sessions.sqlite3")).unwrap();
    let (model, provider, base_url): (String, String, String) = connection
        .query_row(
            "SELECT model, billing_provider, billing_base_url FROM session_model_usage WHERE session_id = ?1 AND task = 'compression'",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(model, "backup-model");
    assert_eq!(provider, "custom");
    assert!(base_url.starts_with(&backup_base), "{base_url}");
}
