#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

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

fn fixture(root: &Path, value: Value) -> String {
    let path = root.join("replies.json");
    std::fs::write(&path, value.to_string()).expect("write fixture");
    path.to_str().expect("UTF-8 path").to_owned()
}

fn seed(root: &Path, config: &str) {
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("state/config.yaml"), config).unwrap();
}

fn chat_json(root: &Path, fixture_path: &str, extra: &[&str]) -> (String, Vec<Value>) {
    let mut args = vec![
        "chat",
        "-q",
        "delegate this",
        "--fixture",
        fixture_path,
        "--json",
    ];
    args.extend_from_slice(extra);
    let output = run(root, &args);
    let stdout = text(&output).to_owned();
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let session = events
        .last()
        .and_then(|event| event["session_id"].as_str())
        .expect("committed event carries session id")
        .to_owned();
    (session, events)
}

fn transcript(root: &Path, session: &str) -> Vec<Value> {
    let output = run(root, &["transcript", session]);
    serde_json::from_str(text(&output)).unwrap()
}

fn subagent_sessions(root: &Path) -> Vec<(String, String, Option<String>, String, String)> {
    let database = rusqlite::Connection::open(root.join("state/sessions.sqlite3")).unwrap();
    let mut statement = database
        .prepare(
            "SELECT session_id, source, parent_session_id, model_config, system_prompt \
             FROM session_metadata WHERE source = 'subagent' ORDER BY started_at, session_id",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn child_message_count(root: &Path, session: &str) -> i64 {
    let database = rusqlite::Connection::open(root.join("state/sessions.sqlite3")).unwrap();
    database
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [session],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn delegated_child_gets_scoped_tools_summary_and_lineage() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(
        root,
        "model:\n  default: parent-model\nagent:\n  max_turns: 6\n",
    );
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {
                        "tasks": [{
                            "goal": "Inspect the fixture child carefully",
                            "context": "shared background"
                        }]
                    }}
                ]}},
                {"reply": {"type": "text", "chunks": ["parent done"]}}
            ],
            "delegation": {"steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "t1", "name": "todo_list", "arguments": {}},
                    {"id": "m1", "name": "memory", "arguments": {"action": "add", "target": "memory", "content": "nope"}},
                    {"id": "c1", "name": "clarify", "arguments": {"questions": [{"question": "ask?"}]}}
                ]}},
                {"reply": {"type": "text", "chunks": ["child summary"]}}
            ]}
        }),
    );
    let (session_id, _) = chat_json(
        root,
        &config,
        &[
            "--toolset",
            "todo",
            "--toolset",
            "clarify",
            "--toolset",
            "memory",
            "--toolset",
            "delegation",
        ],
    );
    let messages = transcript(root, &session_id);
    assert_eq!(messages.last().unwrap()["content"], json!("parent done"));
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let results = delegate_result["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    let entry = &results[0];
    assert_eq!(entry["status"], json!("completed"));
    assert_eq!(entry["summary"], json!("child summary"));
    assert_eq!(entry["exit_reason"], json!("completed"));
    assert_eq!(entry["model"], json!("parent-model"));
    assert!(entry["subagent_id"].as_str().unwrap().starts_with("sa-0-"));
    let trace = entry["tool_trace"].as_array().unwrap();
    assert_eq!(trace.len(), 3);
    assert_eq!(trace[0]["tool"], json!("todo_list"));
    assert_eq!(trace[0]["status"], json!("ok"));
    assert_eq!(trace[1]["tool"], json!("memory"));
    assert_eq!(trace[1]["status"], json!("error"));
    assert_eq!(trace[2]["tool"], json!("clarify"));
    assert_eq!(trace[2]["status"], json!("error"));

    let children = subagent_sessions(root);
    assert_eq!(children.len(), 1);
    let (child_id, source, parent, model_config, system_prompt) = &children[0];
    assert_eq!(source, "subagent");
    assert_eq!(parent.as_deref(), Some(session_id.as_str()));
    assert!(system_prompt.contains("You are a focused subagent"));
    let model_config: Value = serde_json::from_str(model_config).unwrap();
    assert_eq!(model_config["_delegate_from"], json!(session_id));
    assert_eq!(model_config["_subagent_id"], entry["subagent_id"]);
    assert!(child_message_count(root, child_id) >= 4);

    // Child sessions stay out of the default session listing.
    let listed = text(&run(root, &["sessions", "list"])).to_owned();
    assert!(!listed.contains(child_id), "{listed}");
    let all = text(&run(root, &["sessions", "list", "--all"])).to_owned();
    assert!(all.contains(child_id), "{all}");
}

#[test]
fn delegation_route_override_sets_child_model_and_inheritance_keeps_parent() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(root, "model:\n  default: parent-model\n");
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {"goal": "Check route inheritance"}}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ],
            "delegation": {"steps": [{"reply": {"type": "text", "chunks": ["child"]}}]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        delegate_result["results"][0]["model"],
        json!("parent-model")
    );
}

#[test]
fn delegation_model_config_overrides_child_model() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(
        root,
        "model:\n  default: parent-model\ndelegation:\n  model: child-model\n  provider: custom\n",
    );
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {"goal": "Check pinned child model"}}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ],
            "delegation": {"steps": [{"reply": {"type": "text", "chunks": ["child"]}}]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(delegate_result["results"][0]["model"], json!("child-model"));
}

#[test]
fn output_schema_retries_once_in_the_child_conversation() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(root, "model:\n  default: parent-model\n");
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {
                        "tasks": [{
                            "goal": "Produce the address JSON",
                            "output_schema": {
                                "type": "object",
                                "properties": {"city": {"type": "string"}},
                                "required": ["city"]
                            }
                        }]
                    }}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ],
            "delegation": {"steps": [
                {"reply": {"type": "text", "chunks": ["not json"]}},
                {"reply": {"type": "text", "chunks": ["{\"city\": \"Oslo\"}"]}}
            ]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let entry = &delegate_result["results"][0];
    assert_eq!(entry["schema_valid"], json!(true));
    assert_eq!(entry["schema_retries"], json!(1));
    assert_eq!(entry["summary"], json!("{\"city\": \"Oslo\"}"));
    let children = subagent_sessions(root);
    assert_eq!(children.len(), 1);
    let child_messages = transcript(root, &children[0].0);
    assert!(
        child_messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("rejected by the output contract validator"))
        }),
        "{child_messages:?}"
    );
}

#[test]
fn batch_limit_and_per_task_scripts() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(
        root,
        "model:\n  default: parent-model\ndelegation:\n  max_concurrent_children: 1\n",
    );
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {
                        "tasks": [
                            {"goal": "Inspect the first module thoroughly"},
                            {"goal": "Inspect the second module thoroughly"}
                        ]
                    }}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ],
            "delegation": {"per_task": [
                [{"reply": {"type": "text", "chunks": ["alpha"]}}],
                [{"reply": {"type": "text", "chunks": ["beta"]}}]
            ]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        delegate_result["error"]
            .as_str()
            .unwrap()
            .contains("max_concurrent_children is 1"),
        "{delegate_result}"
    );
}

#[test]
fn batch_runs_per_task_scripts_and_preserves_order() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(root, "model:\n  default: parent-model\n");
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {
                        "tasks": [
                            {"goal": "Inspect the first module thoroughly"},
                            {"goal": "Inspect the second module thoroughly"},
                            {"goal": "Inspect the third module thoroughly"}
                        ],
                        "group": "join"
                    }}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ],
            "delegation": {"per_task": [
                [{"reply": {"type": "text", "chunks": ["alpha"]}}],
                [{"reply": {"type": "text", "chunks": ["beta"]}}],
                [{"reply": {"type": "text", "chunks": ["gamma"]}}]
            ]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let results = delegate_result["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for (index, expected) in ["alpha", "beta", "gamma"].iter().enumerate() {
        assert_eq!(
            results[index]["task_index"],
            json!(index),
            "{delegate_result}"
        );
        assert_eq!(
            results[index]["summary"],
            json!(expected),
            "{delegate_result}"
        );
    }
}

#[test]
fn nested_orchestrator_children_respect_max_spawn_depth_and_lineage() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(
        root,
        "model:\n  default: parent-model\ndelegation:\n  max_spawn_depth: 2\n  max_iterations: 5\n",
    );
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {"goal": "Inspect the nested work carefully"}}
                ]}},
                {"reply": {"type": "text", "chunks": ["parent done"]}}
            ],
            "delegation": {"steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "n1", "name": "delegate_task", "arguments": {"goal": "Inspect the deepest work carefully"}}
                ]}},
                {"reply": {"type": "text", "chunks": ["leaf done"]}}
            ]}
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    assert_eq!(messages.last().unwrap()["content"], json!("parent done"));
    let delegate_result: Value = serde_json::from_str(
        messages
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(delegate_result["results"][0]["status"], json!("completed"));
    assert_eq!(delegate_result["results"][0]["summary"], json!("leaf done"));
    let children = subagent_sessions(root);
    assert_eq!(children.len(), 2, "{children:?}");
    let mut parents: Vec<Option<String>> = children.iter().map(|child| child.2.clone()).collect();
    parents.sort();
    assert!(parents.contains(&Some(session_id.clone())));
    let child_id = children
        .iter()
        .find(|child| child.2.as_deref() == Some(session_id.as_str()))
        .unwrap()
        .0
        .clone();
    assert!(parents.contains(&Some(child_id.clone())));
    // Child system prompts reflect depth-derived roles.
    let child_prompt = children
        .iter()
        .find(|child| child.2.as_deref() == Some(session_id.as_str()))
        .unwrap()
        .4
        .clone();
    assert!(child_prompt.contains("CAN spawn your own subagents"));
    assert!(child_prompt.contains("max_spawn_depth=2"));
    let grandchild_prompt = children
        .iter()
        .find(|child| child.2.as_deref() == Some(child_id.as_str()))
        .unwrap()
        .4
        .clone();
    assert!(!grandchild_prompt.contains("CAN spawn your own subagents"));
}

#[test]
fn invalid_delegate_calls_return_upstream_errors() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(root, "model:\n  default: parent-model\n");
    let config = fixture(
        root,
        json!({
            "steps": [
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "d1", "name": "delegate_task", "arguments": {"tasks": []}},
                    {"id": "d2", "name": "delegate_task", "arguments": {"tasks": [{"goal": "TODO"}]}}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ]
        }),
    );
    let (session_id, _) = chat_json(root, &config, &["--toolset", "delegation"]);
    let messages = transcript(root, &session_id);
    let results: Vec<Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(results.len(), 2);
    assert!(
        results[0]["error"]
            .as_str()
            .unwrap()
            .contains("No tasks provided"),
        "{results:?}"
    );
    assert!(
        results[1]["error"]
            .as_str()
            .unwrap()
            .contains("placeholder goal"),
        "{results:?}"
    );
}

#[test]
fn tools_cli_lists_delegation_toolset() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    seed(root, "model:\n  default: test\n");
    let output = run(root, &["tools", "list", "--platform", "cli"]);
    let listing = text(&output);
    assert!(listing.contains("delegation"), "{listing}");
    assert!(listing.contains("Task delegation"), "{listing}");
}

fn read_http_request(socket: &std::net::TcpStream) -> (String, Value) {
    use std::io::{BufRead, BufReader, Read};
    let mut reader = BufReader::new(socket);
    let headers: Vec<String> = (&mut reader)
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
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let authorization = headers
        .iter()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    (authorization, serde_json::from_slice(&body).unwrap())
}

fn serve_http(responses: Vec<Value>) -> (String, std::thread::JoinHandle<Vec<(String, Value)>>) {
    use std::io::Write;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            requests.push(read_http_request(&socket));
            let body = response.to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (base, handle)
}

#[test]
fn explicit_delegation_endpoint_receives_child_turn_on_override_route() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let parent_reply = |content: Value| json!({"choices": [{"message": {"role": "assistant", "content": content}, "finish_reason": "stop"}]});
    let tool_call = json!({"choices": [{"message": {"role": "assistant", "content": null,
        "tool_calls": [{"id": "d1", "type": "function", "function": {
            "name": "delegate_task",
            "arguments": json!({"goal": "Inspect the routed child turn"}).to_string()
        }}]}, "finish_reason": "tool_calls"}]});
    let (parent_base, parent_server) =
        serve_http(vec![tool_call, parent_reply(json!("parent done"))]);
    let (child_base, child_server) = serve_http(vec![parent_reply(json!("child answer"))]);
    seed(
        root,
        &format!(
            "model:\n  default: parent-model\n  base_url: {parent_base}\n  api_mode: chat_completions\ndelegation:\n  model: child-model\n  base_url: {child_base}\n  api_key: child-secret-key\n  api_mode: chat_completions\n"
        ),
    );
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "parent-key")
        .arg("--state-dir")
        .arg(root.join("state"))
        .args([
            "chat",
            "-q",
            "delegate over http",
            "--toolset",
            "delegation",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parent_requests = parent_server.join().unwrap();
    let child_requests = child_server.join().unwrap();
    assert_eq!(parent_requests.len(), 2);
    assert_eq!(child_requests.len(), 1);
    assert_eq!(child_requests[0].0, "Bearer child-secret-key");
    assert_eq!(child_requests[0].1["model"], json!("child-model"));
    assert_eq!(parent_requests[0].1["model"], json!("parent-model"));
    assert_eq!(parent_requests[1].1["model"], json!("parent-model"));
    let tool_result = parent_requests[1].1["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    let result: Value = serde_json::from_str(tool_result).unwrap();
    assert_eq!(result["results"][0]["status"], json!("completed"));
    assert_eq!(result["results"][0]["summary"], json!("child answer"));
    assert_eq!(result["results"][0]["model"], json!("child-model"));
}
