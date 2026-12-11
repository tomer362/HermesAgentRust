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

#[test]
fn selected_profile_budget_and_cli_override_control_model_calls() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    std::fs::create_dir_all(root.join("state")).unwrap();
    std::fs::write(root.join("state/config.yaml"), "agent: {max_turns: 1}\n").unwrap();
    let config = fixture(
        root,
        json!([
            {"reply":{"type":"tool_calls","calls":[
                {"id":"c1","name":"fixture_echo","arguments":{"text":"hello"}}
            ]}},
            {"reply":{"type":"text","chunks":["done"]}}
        ]),
    );
    let limited = run(root, &["chat", "-q", "hello", "--fixture", &config]);
    assert!(
        !limited.status.success(),
        "profile limit must stop after one model call"
    );
    let overridden = run(
        root,
        &[
            "chat",
            "-q",
            "hello",
            "--fixture",
            &config,
            "--max-turns",
            "2",
        ],
    );
    assert!(
        overridden.status.success(),
        "CLI override must permit the second model call: {}",
        String::from_utf8_lossy(&overridden.stderr)
    );
    assert!(String::from_utf8_lossy(&overridden.stdout).contains("done"));
}

#[test]
fn native_file_tool_reads_only_workspace_files() {
    let directory = TempDir::new().expect("temporary workspace");
    let root = directory.path();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "one\nδ\nthree\nlast").unwrap();
    std::fs::write(project.join(".env"), "protected value").unwrap();
    std::fs::create_dir(project.join("docs")).unwrap();
    std::fs::write(project.join("docs").join("intro.md"), "# Hello").unwrap();
    let outside = root.join("outside.txt");
    std::fs::write(&outside, "outside workspace").unwrap();
    std::fs::hard_link(&outside, project.join("linked.txt")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root, project.join("escape")).unwrap();

    let mut calls = vec![
        json!({"id": "page", "name": "read_file", "arguments": {"path": "notes.txt", "offset": -3, "limit": 2}}),
        json!({"id": "traversal", "name": "read_file", "arguments": {"path": "../outside.txt"}}),
        json!({"id": "hard-link", "name": "read_file", "arguments": {"path": "linked.txt"}}),
        json!({"id": "protected", "name": "read_file", "arguments": {"path": ".env"}}),
    ];
    if cfg!(unix) {
        calls.push(json!({"id": "symlink", "name": "read_file", "arguments": {"path": "escape/outside.txt"}}));
    }
    calls.push(json!({"id": "directory", "name": "read_file", "arguments": {"path": "docs"}}));
    let config = fixture(
        root,
        json!([
            {"reply": {"type": "tool_calls", "calls": calls}},
            {"reply": {"type": "text", "chunks": ["done"]}}
        ]),
    );
    let output = run(
        root,
        &[
            "chat",
            "-q",
            "read",
            "--fixture",
            &config,
            "--toolset",
            "file",
            "--workspace",
            project.to_str().unwrap(),
            "--json",
        ],
    );
    let events: Vec<Value> = text(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let id = events.last().unwrap()["session_id"].as_str().unwrap();
    let transcript = run(root, &["transcript", id]);
    let messages: Vec<Value> = serde_json::from_str(text(&transcript)).unwrap();
    let result = |index: usize| -> Value {
        serde_json::from_str(messages[index]["content"].as_str().unwrap()).unwrap()
    };
    assert_eq!(
        result(2),
        json!({
            "content": "2|δ\n3|three",
            "total_lines": 4,
            "file_size": 17,
            "truncated": true,
            "hint": "Use offset=4 to continue reading (showing 2-3 of 4 lines)",
            "is_binary": false,
            "is_image": false,
            "not_found": false,
        })
    );
    for index in 3..(messages.len() - 2) {
        assert!(result(index)["error"].is_string());
    }
    let listing = result(messages.len() - 2);
    assert_eq!(listing["is_directory"], true);
    assert_eq!(listing["total_entries"], 1);
    assert!(listing["content"].as_str().unwrap().ends_with("intro.md"));
    assert!(!text(&transcript).contains("outside workspace"));
    assert!(!text(&transcript).contains("protected value"));

    let overlap = run(
        root,
        &[
            "chat",
            "-q",
            "read",
            "--fixture",
            &config,
            "--toolset",
            "file",
            "--workspace",
            root.to_str().unwrap(),
        ],
    );
    assert!(!overlap.status.success());
    assert!(
        String::from_utf8_lossy(&overlap.stderr)
            .contains("workspace and Hermes state must be separate")
    );
}

#[test]
fn native_write_file_requires_policy_and_current_workspace_content() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("blind.txt"), "original").unwrap();
    std::fs::write(project.join("paged.txt"), "first\nsecond\n").unwrap();
    std::fs::write(
        project.join("redacted.txt"),
        "-----BEGIN PRIVATE KEY-----\nsynthetic\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root, project.join("linked")).unwrap();
    let config = fixture(
        root,
        json!([
            {"reply":{"type":"tool_calls","calls":[
                {"id":"first","name":"write_file","arguments":{"path":"docs/nested/notes.txt","content":"new file δ","approved":true}},
                {"id":"again","name":"write_file","arguments":{"path":"docs/nested/notes.txt","content":"replacement"}},
                {"id":"protected","name":"write_file","arguments":{"path":"AGENTS.md","content":"do not create"}},
                {"id":"escape","name":"write_file","arguments":{"path":"../elsewhere.txt","content":"outside"}},
                {"id":"read-back","name":"read_file","arguments":{"path":"docs/nested/notes.txt"}},
                {"id":"linked-parent","name":"write_file","arguments":{"path":"linked/outside/notes.txt","content":"outside"}},
                {"id":"invalid-json","name":"write_file","arguments":{"path":"invalid/config.json","content":"{\"value\": NaN}"}},
                {"id":"blind","name":"write_file","arguments":{"path":"blind.txt","content":"unsafe"}},
                {"id":"page1","name":"read_file","arguments":{"path":"paged.txt","limit":1}},
                {"id":"incomplete","name":"write_file","arguments":{"path":"paged.txt","content":"unsafe"}},
                {"id":"page2","name":"read_file","arguments":{"path":"paged.txt","offset":2}},
                {"id":"complete","name":"write_file","arguments":{"path":"paged.txt","content":"updated"}},
                {"id":"redacted","name":"read_file","arguments":{"path":"redacted.txt"}},
                {"id":"redacted-write","name":"write_file","arguments":{"path":"redacted.txt","content":"unsafe"}}
            ]}},
            {"reply":{"type":"text","chunks":["done"]}}
        ]),
    );
    let run_write = || {
        let output = run(
            root,
            &[
                "chat",
                "-q",
                "create",
                "--fixture",
                &config,
                "--toolset",
                "file",
                "--workspace",
                project.to_str().unwrap(),
                "--json",
            ],
        );
        let committed: Value = serde_json::from_str(text(&output).lines().last().unwrap()).unwrap();
        let transcript = run(
            root,
            &["transcript", committed["session_id"].as_str().unwrap()],
        );
        serde_json::from_str::<Vec<Value>>(text(&transcript)).unwrap()
    };
    let denied = run_write();
    assert_eq!(denied[2]["effect_disposition"], "none");
    assert!(!project.join("docs").exists());
    assert!(!project.join(".hermes-stage").exists());
    std::fs::write(
        root.join("state/config.yaml"),
        "approvals: {single_query_mode: approve}\n",
    )
    .unwrap();
    let accepted = run_write();
    let result: Value = serde_json::from_str(accepted[2]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["verified"], true);
    assert_eq!(result["dirs_created"], true);
    assert_eq!(result["bytes_written"], "new file δ".len());
    let repeat: Value = serde_json::from_str(accepted[3]["content"].as_str().unwrap()).unwrap();
    assert_eq!(repeat["verified"], true);
    assert_eq!(accepted[4]["effect_disposition"], "none");
    assert_eq!(accepted[5]["effect_disposition"], "none");
    let read: Value = serde_json::from_str(accepted[6]["content"].as_str().unwrap()).unwrap();
    assert_eq!(read["content"], "1|replacement");
    assert_eq!(
        std::fs::read_to_string(project.join("docs/nested/notes.txt")).unwrap(),
        "replacement"
    );
    assert!(!project.join("AGENTS.md").exists());
    assert!(!root.join("elsewhere.txt").exists());
    assert_eq!(accepted[8]["effect_disposition"], "none");
    assert!(!project.join("invalid").exists());
    let result = |index: usize| -> Value {
        serde_json::from_str(accepted[index]["content"].as_str().unwrap()).unwrap()
    };
    for index in [9, 11, 15] {
        assert_eq!(result(index)["stale_write_blocked"], true);
    }
    assert_eq!(result(13)["verified"], true);
    assert_eq!(
        std::fs::read_to_string(project.join("paged.txt")).unwrap(),
        "updated"
    );
    assert_eq!(
        std::fs::read_to_string(project.join("blind.txt")).unwrap(),
        "original"
    );
    #[cfg(unix)]
    {
        let linked: Value = serde_json::from_str(accepted[7]["content"].as_str().unwrap()).unwrap();
        assert!(linked["error"].is_string());
        assert!(!root.join("outside").exists());
    }
}

#[test]
fn streams_tool_turn_and_reuses_durable_transcript_in_a_new_process() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    let first = json!([
        {"role": "user", "content": "echo hello"},
        {"role": "assistant_tool_calls", "calls": [
            {"id": "c1", "name": "fixture_echo", "arguments": {"text": "hello"}}
        ]},
        {"role": "tool", "tool_call_id": "c1", "content": "hello"},
        {"role": "assistant", "content": "Hello there."}
    ]);
    let path = fixture(
        root,
        json!([
            {"expected_messages": [&first[0]], "reply": {
                "type": "tool_calls", "calls": &first[1]["calls"]
            }},
            {"expected_messages": [&first[0], &first[1], &first[2]], "reply": {
                "type": "text", "chunks": ["Hello", " there."]
            }}
        ]),
    );
    let output = run(
        root,
        &["chat", "-q", "echo hello", "--fixture", &path, "--json"],
    );
    let events: Vec<Value> = text(&output)
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"))
        .collect();
    assert_eq!(
        &events[..4],
        &[
            json!({"type": "tool_started", "id": "c1", "name": "fixture_echo"}),
            json!({"type": "tool_finished", "id": "c1"}),
            json!({"type": "text", "delta": "Hello"}),
            json!({"type": "text", "delta": " there."}),
        ]
    );
    assert_eq!(events.len(), 5);
    assert_eq!(events[4]["type"], "committed");
    assert_eq!(events[4]["response"], "Hello there.");
    let session = events[4]["session_id"].as_str().expect("session ID");

    let output = run(root, &["transcript", session]);
    assert_eq!(serde_json::from_str::<Value>(text(&output)).unwrap(), first);

    let mut continued = first.as_array().unwrap().clone();
    continued.push(json!({"role": "user", "content": "continue"}));
    let second_path = fixture(
        root,
        json!([{
            "expected_messages": continued,
            "reply": {"type": "text", "chunks": ["Continued."]}
        }]),
    );
    let output = run(
        root,
        &[
            "chat",
            "-q",
            "continue",
            "--resume",
            session,
            "--fixture",
            &second_path,
        ],
    );
    assert_eq!(text(&output), "Continued.\n");

    continued.push(json!({"role": "assistant", "content": "Continued."}));
    let output = run(root, &["transcript", session]);
    assert_eq!(
        serde_json::from_str::<Value>(text(&output)).unwrap(),
        json!(continued)
    );
}

#[test]
fn failed_turn_saves_input_and_explicit_retry_does_not_duplicate_it() {
    let directory = TempDir::new().expect("temporary profile");
    let root = directory.path();
    let path = fixture(
        root,
        json!([{"reply": {"type": "text", "chunks": ["saved"]}}]),
    );
    let output = run(root, &["chat", "-q", "first", "--fixture", &path, "--json"]);
    let first: Value = serde_json::from_str(text(&output).lines().last().unwrap()).unwrap();
    let session = first["session_id"].as_str().unwrap();
    let before = run(root, &["transcript", session]);

    let path = fixture(root, json!([]));
    let failed = run(
        root,
        &[
            "chat",
            "-q",
            "second",
            "--resume",
            session,
            "--fixture",
            &path,
        ],
    );
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("model fixture ran out"));
    let after = run(root, &["transcript", session]);
    let mut expected: Vec<Value> = serde_json::from_str(text(&before)).unwrap();
    expected.push(json!({"role":"user","content":"second"}));
    assert_eq!(
        serde_json::from_str::<Vec<Value>>(text(&after)).unwrap(),
        expected
    );

    let retry = fixture(
        root,
        json!([{
            "expected_messages": expected,
            "reply": {"type": "text", "chunks": ["recovered"]}
        }]),
    );
    let recovered = run(
        root,
        &["chat", "--retry", "--resume", session, "--fixture", &retry],
    );
    assert_eq!(text(&recovered), "recovered\n");
    expected.push(json!({"role":"assistant","content":"recovered"}));
    let after = run(root, &["transcript", session]);
    assert_eq!(
        serde_json::from_str::<Vec<Value>>(text(&after)).unwrap(),
        expected
    );

    let completed = run(
        root,
        &["chat", "--retry", "--resume", session, "--fixture", &retry],
    );
    assert!(!completed.status.success());
    assert!(String::from_utf8_lossy(&completed.stderr).contains("no unanswered user input"));
}

#[test]
fn isolates_profiles_and_resolves_explicit_pin_then_sticky_selection() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let state = root.join("state");
    let path = fixture(
        root,
        json!([{"reply": {"type": "text", "chunks": ["saved"]}}]),
    );

    let output = run(root, &["profile", "create", " Work ", "--no-alias"]);
    assert!(text(&output).contains("created at") && text(&output).contains("work"));
    assert!(run(root, &["profile", "use", "work"]).status.success());

    let output = run(
        root,
        &["chat", "-q", "profile work", "--fixture", &path, "--json"],
    );
    let terminal: Value = serde_json::from_str(text(&output).lines().last().unwrap()).unwrap();
    let session = terminal["session_id"].as_str().unwrap();
    assert!(state.join("profiles/work/sessions.sqlite3").is_file());
    assert!(!state.join("sessions.sqlite3").exists());

    assert!(run(root, &["transcript", session]).status.success());
    assert!(
        !run(root, &["--profile", "default", "transcript", session])
            .status
            .success()
    );
    assert!(run(root, &["profile", "use", "default"]).status.success());
    assert!(!state.join("active_profile").exists());
    assert!(
        run(root, &["-p", "WORK", "transcript", session])
            .status
            .success()
    );

    let from_pin = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state.join("profiles/work"))
        .args(["transcript", session])
        .output()
        .unwrap();
    assert!(from_pin.status.success());
    assert!(
        !run(root, &["-p", "../other", "transcript", session])
            .status
            .success()
    );

    std::fs::write(state.join("active_profile"), "gone\n").unwrap();
    let stale = run(root, &["transcript", session]);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("profile gone is unavailable"));
    let listing = run(root, &["profile", "list"]);
    assert!(text(&listing).contains("◆default"));
    assert!(
        !run(root, &["-p", "gone", "profile", "list"])
            .status
            .success()
    );
}

#[cfg(unix)]
#[test]
fn profile_selection_refuses_linked_state_and_active_markers() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let state = root.join("state");
    let path = fixture(
        root,
        json!([{"reply": {"type": "text", "chunks": ["saved"]}}]),
    );
    assert!(run(root, &["profile", "create", "work"]).status.success());
    let output = run(
        root,
        &["chat", "-q", "default only", "--fixture", &path, "--json"],
    );
    let committed: Value = serde_json::from_str(text(&output).lines().last().unwrap()).unwrap();
    let session = committed["session_id"].as_str().unwrap();

    let profile = state.join("profiles/work");
    let linked_db = profile.join("sessions.sqlite3");
    symlink(state.join("sessions.sqlite3"), &linked_db).unwrap();
    let linked = run(root, &["-p", "work", "transcript", session]);
    assert!(!linked.status.success());
    assert!(String::from_utf8_lossy(&linked.stderr).contains("local regular files"));
    std::fs::remove_file(linked_db).unwrap();

    std::fs::rename(profile.join("locks"), profile.join("old-locks")).unwrap();
    symlink(state.join("locks"), profile.join("locks")).unwrap();
    let linked = run(root, &["-p", "work", "transcript", session]);
    assert!(!linked.status.success());
    assert!(String::from_utf8_lossy(&linked.stderr).contains("invalid session lock directory"));

    let alternate = root.join("outside");
    std::fs::write(&alternate, "work\n").unwrap();
    symlink(alternate, state.join("active_profile")).unwrap();
    let linked = run(root, &["transcript", session]);
    assert!(!linked.status.success());
    assert!(String::from_utf8_lossy(&linked.stderr).contains("active profile marker"));
}

#[test]
fn native_todo_toolset_replays_its_snapshot_across_processes() {
    let directory = TempDir::new().unwrap();
    let root = directory.path();
    let item = json!({"id": "a", "content": "Verify the port", "status": "pending"});
    let tool_fixture = |arguments| {
        fixture(
            root,
            json!([
                {"reply": {"type": "tool_calls", "calls": [
                    {"id": "call-1", "name": "todo_list", "arguments": arguments}
                ]}},
                {"reply": {"type": "text", "chunks": ["done"]}}
            ]),
        )
    };

    let first = tool_fixture(json!({"todos": [item.clone()]}));
    let output = run(
        root,
        &[
            "chat",
            "-q",
            "write",
            "--fixture",
            &first,
            "--toolset",
            "todo",
            "--json",
        ],
    );
    let committed: Value = serde_json::from_str(text(&output).lines().last().unwrap()).unwrap();
    let session = committed["session_id"].as_str().unwrap();

    let read = tool_fixture(json!({}));
    let disabled = run(
        root,
        &[
            "chat",
            "-q",
            "read",
            "--fixture",
            &read,
            "--resume",
            session,
            "--toolset",
            "memory",
        ],
    );
    assert_eq!(text(&disabled).trim(), "done");
    let output = run(root, &["transcript", session]);
    let history: Vec<Value> = serde_json::from_str(text(&output)).unwrap();
    let blocked = &history[history.len() - 2];
    assert_eq!(blocked["effect_disposition"], "none");
    assert_eq!(blocked["tool_call_id"], "call-1");
    assert!(blocked["content"].as_str().unwrap().contains("todo_list"));

    let output = run(
        root,
        &[
            "chat",
            "-q",
            "read again",
            "--fixture",
            &read,
            "--toolset",
            "todo",
            "--resume",
            session,
        ],
    );
    assert_eq!(text(&output).trim(), "done");
    let output = run(root, &["transcript", session]);
    let history: Vec<Value> = serde_json::from_str(text(&output)).unwrap();
    let result: Value =
        serde_json::from_str(history[history.len() - 2]["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["todos"], json!([item]));
    assert_eq!(result["revision"], 1);
}
