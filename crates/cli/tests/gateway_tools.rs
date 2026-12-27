#![forbid(unsafe_code)]

use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "synthetic-gateway-key-32-characters";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Reply {
    content_type: &'static str,
    body: String,
}

fn json_reply(body: Value) -> Reply {
    Reply {
        content_type: "application/json",
        body: body.to_string(),
    }
}

fn sse(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
        .collect()
}

/// Serve scripted replies in order and return each request body.
async fn provider(
    replies: Vec<Reply>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<Value>>) {
    let count = replies.len();
    let mut replies = replies.into_iter();
    provider_with(count, move |_, _| replies.next().expect("scripted reply")).await
}

/// Serve `count` replies computed from the request index and body.
async fn provider_with(
    count: usize,
    mut reply_for: impl FnMut(usize, &Value) -> Reply + Send + 'static,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut requests: Vec<Value> = Vec::new();
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap();
            while bytes.len() < header_end + length {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
            let reply = reply_for(requests.len(), &request);
            requests.push(request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.content_type,
                reply.body.len(),
                reply.body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (address, task)
}

fn start_gateway(
    state: &Path,
    workspace: &Path,
    config_tail: &str,
    mode: &str,
    credential: (&str, &str),
    provider: std::net::SocketAddr,
) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  api_mode: {mode}\n  base_url: http://{provider}/v1/\n{config_tail}"
        ),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .current_dir(workspace)
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env(credential.0, credential.1)
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder", "gateway"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout.take(512))
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (child, base)
}

/// `(role, payload)` of every stored row in order.
fn stored(state: &Path) -> Vec<(String, Value)> {
    let database =
        rusqlite::Connection::open(state.join("profiles/coder/sessions.sqlite3")).unwrap();
    let mut statement = database
        .prepare("SELECT payload FROM messages ORDER BY sequence")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|payload| {
            let payload: Value = serde_json::from_str(&payload.unwrap()).unwrap();
            (payload["role"].as_str().unwrap().to_owned(), payload)
        })
        .collect()
}

struct Mode {
    name: &'static str,
    credential: (&'static str, &'static str),
}

const MODES: [Mode; 3] = [
    Mode {
        name: "chat_completions",
        credential: ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
    },
    Mode {
        name: "anthropic_messages",
        credential: ("HERMES_ANTHROPIC_MESSAGES_API_KEY", "provider-secret"),
    },
    Mode {
        name: "codex_responses",
        credential: ("HERMES_RESPONSES_API_KEY", "provider-secret"),
    },
];

fn tool_call(mode: &str, name: &str, arguments: &Value) -> Reply {
    json_reply(match mode {
        "chat_completions" => json!({"choices":[{"message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"call_1","type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}}]},
            "finish_reason":"tool_calls"}]}),
        "anthropic_messages" => json!({"role":"assistant","stop_reason":"tool_use","content":[
            {"type":"tool_use","id":"call_1","name":name,"input":arguments}]}),
        _ => json!({"status":"completed","output":[
            {"type":"function_call","status":"completed","call_id":"call_1","name":name,
             "arguments":arguments.to_string()}]}),
    })
}

fn final_text(mode: &str, text: &str) -> Reply {
    json_reply(match mode {
        "chat_completions" => {
            json!({"choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}]})
        }
        "anthropic_messages" => json!({"role":"assistant","stop_reason":"end_turn",
            "content":[{"type":"text","text":text}]}),
        _ => json!({"status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}),
    })
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}

#[tokio::test]
async fn buffered_turn_runs_the_tool_and_returns_the_final_text_in_every_mode() {
    for mode in MODES {
        let workspace = tempdir().unwrap();
        std::fs::write(workspace.path().join("note.txt"), "needle contents\n").unwrap();
        let (address, task) = provider(vec![
            tool_call(mode.name, "read_file", &json!({"path": "note.txt"})),
            final_text(mode.name, "The file says needle."),
        ])
        .await;
        let state = tempdir().unwrap();
        let (_child, base) = start_gateway(
            state.path(),
            workspace.path(),
            "",
            mode.name,
            mode.credential,
            address,
        );
        let response = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(KEY)
            .json(&json!({"messages":[{"role":"user","content":"Read the note"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{}", mode.name);
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["choices"][0]["message"]["content"], "The file says needle.",
            "{}",
            mode.name
        );
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert!(body["choices"][0]["message"].get("tool_calls").is_none());

        let requests = task.await.unwrap();
        assert!(
            requests[1].to_string().contains("needle contents"),
            "{}: second request lacks the tool result: {}",
            mode.name,
            requests[1]
        );
        let rows = stored(state.path());
        let roles: Vec<&str> = rows.iter().map(|(role, _)| role.as_str()).collect();
        assert_eq!(
            roles,
            ["user", "assistant_tool_calls", "tool", "assistant"],
            "{}",
            mode.name
        );
        assert_eq!(rows[1].1["calls"][0]["id"], "call_1");
        assert_eq!(rows[2].1["tool_call_id"], "call_1");
        assert!(
            rows[2].1["content"]
                .as_str()
                .unwrap()
                .contains("needle contents")
        );
        assert_eq!(rows[3].1["content"], "The file says needle.");
    }
}

#[tokio::test]
async fn streamed_turn_reports_tool_progress_then_the_final_text() {
    let workspace = tempdir().unwrap();
    std::fs::write(workspace.path().join("note.txt"), "needle contents\n").unwrap();
    let (address, task) = provider(vec![
        Reply {
            content_type: "text/event-stream",
            body: sse(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1",
                    "type":"function","function":{"name":"read_file",
                    "arguments":"{\"path\":\"dir/note.txt\"}"}}]},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ]),
        },
        Reply {
            content_type: "text/event-stream",
            body: sse(&[
                json!({"choices":[{"index":0,"delta":{"content":"Done"},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            ]),
        },
    ])
    .await;
    std::fs::create_dir(workspace.path().join("dir")).unwrap();
    std::fs::write(workspace.path().join("dir/note.txt"), "needle contents\n").unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "",
        MODES[0].name,
        MODES[0].credential,
        address,
    );
    let response = client()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"stream":true,"messages":[{"role":"user","content":"Read the note"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    let progress: Vec<Value> = text
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("event: hermes.tool.progress\ndata: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert_eq!(
        progress,
        [
            json!({"tool":"read_file","emoji":"\u{1f4d6}","label":"note.txt",
                   "toolCallId":"call_1","status":"running"}),
            json!({"tool":"read_file","toolCallId":"call_1","status":"completed"}),
        ],
        "{text}"
    );
    let running = text.find("\"status\":\"running\"").unwrap();
    let content = text.find("\"content\":\"Done\"").unwrap();
    assert!(running < content, "{text}");
    assert!(text.contains("\"finish_reason\":\"stop\""));
    assert!(text.ends_with("data: [DONE]\n\n"));
    let requests = task.await.unwrap();
    assert!(requests[1].to_string().contains("needle contents"));
}

#[tokio::test]
async fn streamed_mcp_progress_and_elicitation_round_trip() {
    let Some(python) = python() else { return };
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let trace = state.path().join("mcp-trace.jsonl");
    let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../tools/tests/fake_mcp_server.py");
    let config_tail = format!(
        "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_MODE: interactive\n      FAKE_MCP_TRACE: {}\n",
        json!(python),
        json!(script),
        json!(trace),
    );
    let (address, task) = provider(vec![
        stream_tool_call("call_1", "mcp__fake__progress", &json!({})),
        stream_tool_call("call_2", "mcp__fake__elicit", &json!({})),
        stream_text("Done"),
    ])
    .await;
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        &config_tail,
        MODES[0].name,
        MODES[0].credential,
        address,
    );
    let mut response = open_stream(&base).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let mut seen = String::new();
    let progress = next_sse_event(&mut response, &mut seen, "hermes.mcp.progress").await;
    assert_eq!(progress["message"], json!("stage one [REDACTED]"));
    assert_eq!(progress["progress"], json!(1.0));
    assert_eq!(progress["total"], json!(2.0));
    assert!(!seen.contains("secret-value"), "{seen}");
    let clarify = next_sse_event(&mut response, &mut seen, "clarify.request").await;
    assert_eq!(clarify["event"], json!("clarify.request"));
    assert_eq!(clarify["choices"], json!(["Yes", "No"]));
    let question = clarify["question"].as_str().unwrap();
    assert!(question.contains("Approve access"), "{question}");
    assert!(!question.contains("secret-value"), "{question}");
    let run_id = clarify["run_id"].as_str().unwrap();
    let request_id = clarify["request_id"].as_str().unwrap();
    let answered = client()
        .post(format!("{base}/v1/runs/{run_id}/clarify"))
        .bearer_auth(KEY)
        .json(&json!({"request_id": request_id, "answer": "Yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(answered.status(), reqwest::StatusCode::OK);
    read_to_end(&mut response, &mut seen).await;
    assert!(seen.contains("\"content\":\"Done\""), "{seen}");
    assert!(seen.contains("data: [DONE]"), "{seen}");
    let trace_text = std::fs::read_to_string(&trace).unwrap_or_default();
    let entries: Vec<Value> = trace_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9001)
                && entry["result"]["action"] == json!("accept")
                && entry["result"]["content"]["approved"] == json!(true)
        }),
        "elicitation response missing from trace: {trace_text}"
    );
    assert_eq!(task.await.unwrap().len(), 3);
}

#[tokio::test]
async fn workspace_writes_follow_the_approval_settings_without_a_prompt() {
    for (config_tail, written) in [
        ("", false),
        ("approvals:\n  mode: off\n", true),
        ("approvals:\n  unattended_mode: approve\n", true),
        ("approvals:\n  single_query_mode: approve\n", false),
    ] {
        let workspace = tempdir().unwrap();
        let mode = &MODES[0];
        let (address, task) = provider(vec![
            tool_call(
                mode.name,
                "write_file",
                &json!({"path": "out.txt", "content": "written"}),
            ),
            final_text(mode.name, "Finished."),
        ])
        .await;
        let state = tempdir().unwrap();
        let (_child, base) = start_gateway(
            state.path(),
            workspace.path(),
            config_tail,
            mode.name,
            mode.credential,
            address,
        );
        let response = client()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(KEY)
            .json(&json!({"messages":[{"role":"user","content":"Write it"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{config_tail}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "Finished.");
        assert_eq!(
            workspace.path().join("out.txt").exists(),
            written,
            "{config_tail}"
        );
        let requests = task.await.unwrap();
        let result = requests[1].to_string();
        if written {
            assert!(result.contains("bytes_written"), "{result}");
        } else {
            assert!(
                result.contains("no approval channel is available"),
                "{result}"
            );
        }
    }
}

#[tokio::test]
async fn the_profile_budget_and_toolset_selection_apply() {
    // A budget of one model call cannot reach the follow-up reply after a tool round.
    let workspace = tempdir().unwrap();
    let mode = &MODES[0];
    let (address, task) = provider(vec![tool_call(mode.name, "todo_list", &json!({}))]).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "agent:\n  max_turns: 1\n",
        mode.name,
        mode.credential,
        address,
    );
    let response = client()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":"Plan"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(task.await.unwrap().len(), 1);
    let roles: Vec<String> = stored(state.path())
        .into_iter()
        .map(|(role, _)| role)
        .collect();
    assert_eq!(roles, ["user", "assistant_tool_calls", "tool"]);

    // An explicit empty platform list sends no tools.
    let (address, task) = provider(vec![final_text(mode.name, "Plain")]).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "platform_toolsets:\n  api_server: []\n",
        mode.name,
        mode.credential,
        address,
    );
    let response = client()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":"Hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(task.await.unwrap()[0].get("tools").is_none());
}

fn stream_tool_call(id: &str, name: &str, arguments: &Value) -> Reply {
    Reply {
        content_type: "text/event-stream",
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":name,
                "arguments":arguments.to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]),
    }
}

fn stream_text(text: &str) -> Reply {
    Reply {
        content_type: "text/event-stream",
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ]),
    }
}

fn write_call(id: &str, path: &str) -> Reply {
    stream_tool_call(
        id,
        "write_file",
        &json!({"path": path, "content": "written"}),
    )
}

fn python() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn find_sse_event(seen: &str, name: &str) -> Option<Value> {
    let prefix = format!("event: {name}\ndata: ");
    seen.split("\n\n").find_map(|frame| {
        frame
            .strip_prefix(&prefix)
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
    })
}

async fn next_sse_event(response: &mut reqwest::Response, seen: &mut String, name: &str) -> Value {
    loop {
        if let Some(payload) = find_sse_event(seen, name) {
            return payload;
        }
        match response.chunk().await.unwrap() {
            Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
            None => panic!("stream ended before {name}: {seen}"),
        }
    }
}

async fn open_stream(base: &str) -> reqwest::Response {
    client()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"stream":true,"messages":[{"role":"user","content":"Write it"}]}))
        .send()
        .await
        .unwrap()
}

/// Read until `needle` has arrived or the stream ends.
async fn read_until(response: &mut reqwest::Response, seen: &mut String, needle: &str) {
    while !seen.contains(needle) {
        match response.chunk().await.unwrap() {
            Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
            None => return,
        }
    }
}

/// The prompt frame is complete once its choices have arrived.
const PROMPT_COMPLETE: &str = "\"choices\":[\"once\"";

async fn read_to_end(response: &mut reqwest::Response, seen: &mut String) {
    while let Some(chunk) = response.chunk().await.unwrap() {
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

/// Every `approval.request` payload in what has been read so far.
fn approval_events(seen: &str) -> Vec<Value> {
    seen.split("\n\n")
        .filter_map(|frame| frame.strip_prefix("event: approval.request\ndata: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

async fn next_prompt(response: &mut reqwest::Response, seen: &mut String) -> Value {
    read_until(response, seen, PROMPT_COMPLETE).await;
    // The frame is only whole once its blank line has arrived.
    read_until(response, seen, "}\n\n").await;
    approval_events(seen).remove(0)
}

async fn post_answer(
    base: &str,
    run_id: &str,
    key: Option<&str>,
    body: Vec<u8>,
) -> (reqwest::StatusCode, Value) {
    let mut request = client()
        .post(format!("{base}/v1/runs/{run_id}/approval"))
        .header("Content-Type", "application/json")
        .body(body);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn answer(base: &str, event: &Value, choice: &str) -> (reqwest::StatusCode, Value) {
    let body = json!({"choice": choice, "request_id": event["request_id"]});
    post_answer(
        base,
        event["run_id"].as_str().unwrap(),
        Some(KEY),
        body.to_string().into_bytes(),
    )
    .await
}

struct Gateway {
    workspace: tempfile::TempDir,
    state: tempfile::TempDir,
    base: String,
    provider: tokio::task::JoinHandle<Vec<Value>>,
    _child: ChildGuard,
}

async fn gateway_with(replies: Vec<Reply>, config_tail: &str) -> Gateway {
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (address, provider) = provider(replies).await;
    let (child, base) = start_gateway(
        state.path(),
        workspace.path(),
        config_tail,
        MODES[0].name,
        MODES[0].credential,
        address,
    );
    Gateway {
        workspace,
        state,
        base,
        provider,
        _child: child,
    }
}

#[tokio::test]
async fn streamed_write_prompts_and_a_one_time_answer_runs_it_once() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "",
    )
    .await;
    let base = &gateway.base;
    let mut response = open_stream(base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    assert_eq!(event["event"], "approval.request");
    assert_eq!(
        event["choices"],
        json!(["once", "session", "always", "deny"])
    );
    assert_eq!(event["allow_permanent"], true);
    assert_eq!(event["timeout_s"], 300);
    assert!(
        event["run_id"].as_str().unwrap().starts_with("chatcmpl-"),
        "{event}"
    );
    assert!(event["command"].as_str().unwrap().contains("out.txt"));
    assert!(!gateway.workspace.path().join("out.txt").exists());

    let (status, body) = answer(base, &event, "once").await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["object"], "hermes.run.approval_response");
    assert_eq!(body["choice"], "once");
    assert_eq!(body["resolved"], 1);
    assert_eq!(body["request_id"], event["request_id"]);
    read_to_end(&mut response, &mut seen).await;
    assert!(seen.contains("\"content\":\"Done\""), "{seen}");
    assert_eq!(
        std::fs::read_to_string(gateway.workspace.path().join("out.txt")).unwrap(),
        "written"
    );
    // A finished run has no approval session left to answer.
    let (status, body) = answer(base, &event, "once").await;
    assert_eq!(status, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "approval_not_active");
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_session_answer_covers_the_same_write_for_the_rest_of_the_turn() {
    let gateway = gateway_with(
        vec![
            write_call("call_1", "out.txt"),
            write_call("call_2", "out.txt"),
            stream_text("Done"),
        ],
        "",
    )
    .await;
    let mut response = open_stream(&gateway.base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    assert_eq!(
        answer(&gateway.base, &event, "session").await.0,
        reqwest::StatusCode::OK
    );
    read_to_end(&mut response, &mut seen).await;
    assert_eq!(approval_events(&seen).len(), 1, "{seen}");
    assert!(gateway.workspace.path().join("out.txt").exists());
    let requests = gateway.provider.await.unwrap();
    // The second call reached the tool: its result is not an approval refusal.
    let results = requests[2].to_string();
    assert_eq!(results.matches("bytes_written").count(), 2, "{results}");
}

#[tokio::test]
async fn an_always_answer_persists_for_later_requests_in_the_profile() {
    let gateway = gateway_with(
        vec![
            write_call("call_1", "out.txt"),
            stream_text("One"),
            write_call("call_2", "other.txt"),
            stream_text("Two"),
            write_call("call_3", "out.txt"),
            stream_text("Three"),
        ],
        "",
    )
    .await;
    let base = &gateway.base;
    let mut response = open_stream(base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    assert_eq!(
        answer(base, &event, "always").await.0,
        reqwest::StatusCode::OK
    );
    read_to_end(&mut response, &mut seen).await;
    assert!(gateway.workspace.path().join("out.txt").exists());
    let list = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(gateway.state.path())
        .args(["--profile", "coder", "approvals", "list"])
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(listed.contains("path:out.txt"), "{listed}");

    // Another file still prompts.
    let mut response = open_stream(base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    assert!(event["command"].as_str().unwrap().contains("other.txt"));
    assert_eq!(
        answer(base, &event, "deny").await.0,
        reqwest::StatusCode::OK
    );
    read_to_end(&mut response, &mut seen).await;

    // The granted file does not, in a new request.
    let mut response = open_stream(base).await;
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert!(approval_events(&seen).is_empty(), "{seen}");
    assert!(seen.contains("\"content\":\"Three\""), "{seen}");
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_deny_answer_refuses_the_write_and_tells_the_model() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Understood")],
        "",
    )
    .await;
    let mut response = open_stream(&gateway.base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    let (status, body) = answer(&gateway.base, &event, "deny").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(body["choice"], "deny");
    read_to_end(&mut response, &mut seen).await;
    assert!(!gateway.workspace.path().join("out.txt").exists());
    let requests = gateway.provider.await.unwrap();
    assert!(
        requests[1].to_string().contains("denied approval"),
        "{}",
        requests[1]
    );
}

#[tokio::test]
async fn an_unanswered_prompt_times_out_to_a_refusal() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Understood")],
        "approvals:\n  timeout: 1\n",
    )
    .await;
    let mut response = open_stream(&gateway.base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    assert_eq!(event["timeout_s"], 1);
    read_to_end(&mut response, &mut seen).await;
    assert!(!gateway.workspace.path().join("out.txt").exists());
    let requests = gateway.provider.await.unwrap();
    assert!(
        requests[1].to_string().contains("approval deadline"),
        "{}",
        requests[1]
    );
    let (status, body) = answer(&gateway.base, &event, "once").await;
    assert_eq!(status, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "approval_not_active");
}

#[tokio::test]
async fn answers_must_be_authenticated_valid_and_bound_to_the_pending_request() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "",
    )
    .await;
    let base = &gateway.base;
    let mut response = open_stream(base).await;
    let mut seen = String::new();
    let event = next_prompt(&mut response, &mut seen).await;
    let run_id = event["run_id"].as_str().unwrap();
    let good = json!({"choice": "once", "request_id": event["request_id"]})
        .to_string()
        .into_bytes();

    for key in [None, Some("wrong-gateway-key-0000000000000")] {
        let (status, body) = post_answer(base, run_id, key, good.clone()).await;
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "gateway_auth_failed");
    }
    let (status, body) = post_answer(base, "chatcmpl-unknown", Some(KEY), good.clone()).await;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "run_not_found");
    assert_eq!(body["error"]["message"], "Run not found: chatcmpl-unknown");

    let (status, body) = post_answer(base, run_id, Some(KEY), b"{".to_vec()).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["message"], "Invalid JSON");
    for (payload, code) in [
        (json!({"choice": "maybe"}), "invalid_approval_choice"),
        (json!({}), "invalid_approval_choice"),
        (
            json!({"choice": "once", "request_id": " "}),
            "invalid_approval_request",
        ),
        (
            json!({"choice": "once", "request_id": "x".repeat(257)}),
            "invalid_approval_request",
        ),
    ] {
        let (status, body) =
            post_answer(base, run_id, Some(KEY), payload.to_string().into_bytes()).await;
        assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{payload}");
        assert_eq!(body["error"]["code"], code, "{payload}");
    }
    let (_, body) = post_answer(base, run_id, Some(KEY), b"{\"choice\":\"x\"}".to_vec()).await;
    assert_eq!(
        body["error"]["message"],
        "Invalid approval choice; expected one of: always, deny, once, session"
    );

    // An answer for another request does not resolve this one.
    let (status, body) = post_answer(
        base,
        run_id,
        Some(KEY),
        json!({"choice": "once", "request_id": "not-this-request"})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "approval_not_pending");
    assert_eq!(
        body["error"]["message"],
        format!("Run has no pending approval: {run_id}")
    );
    assert!(!gateway.workspace.path().join("out.txt").exists());

    // The prompt is still answerable, and the alias `approve` means once.
    let (status, body) = post_answer(
        base,
        run_id,
        Some(KEY),
        json!({"choice": " Approve ", "request_id": event["request_id"]})
            .to_string()
            .into_bytes(),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["choice"], "once");
    read_to_end(&mut response, &mut seen).await;
    assert!(gateway.workspace.path().join("out.txt").exists());
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn streamed_writes_skip_the_prompt_when_the_profile_turns_approvals_off() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "approvals:\n  mode: off\n",
    )
    .await;
    let mut response = open_stream(&gateway.base).await;
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert!(approval_events(&seen).is_empty(), "{seen}");
    assert!(gateway.workspace.path().join("out.txt").exists());
    gateway.provider.await.unwrap();
}

#[cfg(unix)]
fn tool_results(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "tool")
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect()
}

/// The `session_id` of the background process an earlier terminal result in `request` holds.
#[cfg(unix)]
fn background_id(request: &Value) -> String {
    tool_results(request)
        .iter()
        .find_map(|content| {
            let value: Value = serde_json::from_str(content).ok()?;
            value["session_id"].as_str().map(str::to_owned)
        })
        .expect("a background session id in the history")
}

#[cfg(unix)]
fn last_tool_result(request: &Value) -> Value {
    serde_json::from_str(tool_results(request).last().expect("a tool result")).unwrap()
}

#[cfg(unix)]
fn process_alive(pid: u64) -> bool {
    let output = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("inspect process state");
    let state = String::from_utf8_lossy(&output.stdout);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

#[cfg(unix)]
async fn chat(
    base: &str,
    session: Option<&str>,
    text: &str,
) -> (reqwest::StatusCode, Option<String>) {
    let mut request = client()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":text}]}));
    if let Some(session) = session {
        request = request.header("X-Hermes-Session-Id", session);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let session = response
        .headers()
        .get("X-Hermes-Session-Id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    (status, session)
}

#[cfg(unix)]
const TERMINAL: &str = "platform_toolsets:\n  api_server:\n    - terminal\n";

#[cfg(unix)]
#[tokio::test]
async fn background_processes_outlive_requests_and_are_scoped_to_their_session() {
    let mode = MODES[0].name;
    // Requests: 0 start | 2 own poll | 4 other poll | 6 other kill | 8 other list |
    // 10 own list | 12 own kill; each tool call is followed by a final reply.
    let mut id = String::new();
    let (address, task) = provider_with(14, move |index, request| {
        if index == 2 {
            id = background_id(request);
        }
        match index {
            0 => tool_call(
                mode,
                "terminal",
                &json!({"command": "sleep 300", "background": true}),
            ),
            2 | 4 => tool_call(
                mode,
                "process_manage",
                &json!({"action": "poll", "session_id": id}),
            ),
            6 => tool_call(
                mode,
                "process_manage",
                &json!({"action": "kill", "session_id": id}),
            ),
            8 | 10 => tool_call(mode, "process_manage", &json!({"action": "list"})),
            12 => tool_call(
                mode,
                "process_manage",
                &json!({"action": "kill", "session_id": id}),
            ),
            _ => final_text(mode, "done"),
        }
    })
    .await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        TERMINAL,
        mode,
        MODES[0].credential,
        address,
    );
    let (status, owner) = chat(&base, None, "start a server").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let owner = owner.expect("session id header");
    // Request 2 is a new request (a new Tools set) of the same session: the process is still
    // there.
    let (status, _) = chat(&base, Some(&owner), "check it").await;
    assert_eq!(status, reqwest::StatusCode::OK);

    // Another session is handed the id and cannot poll, kill or list it.
    let (status, other) = chat(&base, None, "poll the foreign id").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let other = other.expect("session id header");
    assert_ne!(other, owner);
    for text in ["kill the foreign id", "list"] {
        let (status, _) = chat(&base, Some(&other), text).await;
        assert_eq!(status, reqwest::StatusCode::OK);
    }
    let (status, _) = chat(&base, Some(&owner), "list mine").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let (status, _) = chat(&base, Some(&owner), "kill it").await;
    assert_eq!(status, reqwest::StatusCode::OK);

    let requests = task.await.unwrap();
    let started = last_tool_result(&requests[1]);
    let pid = started["pid"].as_u64().expect("pid");
    assert_eq!(started["exit_code"], 0);
    let own_poll = last_tool_result(&requests[3]);
    assert_eq!(own_poll["status"], "running", "{own_poll}");
    assert_eq!(own_poll["session_id"], started["session_id"]);
    for index in [5, 7] {
        let foreign = last_tool_result(&requests[index]);
        assert_eq!(foreign["status"], "not_found", "{foreign}");
    }
    let other_list = last_tool_result(&requests[9]);
    assert_eq!(other_list["processes"], json!([]), "{other_list}");
    let own_list = last_tool_result(&requests[11]);
    assert_eq!(own_list["processes"].as_array().unwrap().len(), 1);
    assert_eq!(own_list["processes"][0]["owner_task_id"], owner);
    let killed = last_tool_result(&requests[13]);
    assert_eq!(killed["status"], "killed", "{killed}");
    assert!(!process_alive(pid));
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_shutdown_kills_background_processes() {
    let mode = MODES[0].name;
    let (address, task) = provider_with(2, move |index, _| match index {
        0 => tool_call(
            mode,
            "terminal",
            &json!({"command": "sleep 300", "background": true}),
        ),
        _ => final_text(mode, "started"),
    })
    .await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (mut child, base) = start_gateway(
        state.path(),
        workspace.path(),
        TERMINAL,
        mode,
        MODES[0].credential,
        address,
    );
    let (status, _) = chat(&base, None, "start a server").await;
    assert_eq!(status, reqwest::StatusCode::OK);
    let requests = task.await.unwrap();
    let pid = last_tool_result(&requests[1])["pid"].as_u64().expect("pid");
    assert!(process_alive(pid), "the process outlives its request");
    let status = Command::new("kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    child.0.wait().unwrap();
    for _ in 0..50 {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("background process {pid} survived the gateway");
}
