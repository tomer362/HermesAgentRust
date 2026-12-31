#![forbid(unsafe_code)]

use hermes_acp::client::{
    ClientCapabilities, SessionUpdateProjection, StreamedReply, handle_server_request,
    handle_server_request_with_capabilities, observe_session_update,
};
use hermes_acp::protocol::{acp_client_method_not_found, acp_method_not_found, acp_session_busy};
use hermes_acp::terminal::TerminalBridge;
use serde_json::{Value, json};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
fn echo_exit(code: i32) -> Value {
    json!({
        "command": "sh",
        "args": ["-c", format!("printf hello; printf err >&2; exit {code}")],
    })
}

#[cfg(windows)]
fn echo_exit(code: i32) -> Value {
    json!({
        "command": "cmd",
        "args": ["/C", format!("echo hello & echo err 1>&2 & exit {code}")],
    })
}

#[cfg(unix)]
fn long_output() -> Value {
    json!({"command": "sh", "args": ["-c", "printf 0123456789abcdefghij"], "outputByteLimit": 8})
}

#[cfg(windows)]
fn long_output() -> Value {
    json!({"command": "cmd", "args": ["/C", "echo 0123456789abcdefghij"], "outputByteLimit": 8})
}

#[cfg(unix)]
fn long_running() -> Value {
    json!({"command": "sh", "args": ["-c", "sleep 30"]})
}

#[cfg(windows)]
fn long_running() -> Value {
    json!({"command": "cmd", "args": ["/C", "ping -n 30 127.0.0.1 >NUL"]})
}

#[test]
fn terminal_bridge_runs_waits_outputs_and_releases_with_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let bridge = TerminalBridge::new(&workspace)
        .unwrap()
        .with_max_output_bytes(64)
        .with_max_terminals(2);

    let mut create = echo_exit(3);
    create["cwd"] = json!(workspace.to_string_lossy());
    let created = bridge.handle_request("terminal/create", &create).unwrap();
    let terminal_id = created["terminalId"].as_str().unwrap().to_owned();
    assert!(terminal_id.starts_with("term-"));
    assert_eq!(bridge.len(), 1);
    let exit = bridge
        .handle_request(
            "terminal/wait_for_exit",
            &json!({"terminalId": terminal_id, "timeoutMs": 5000}),
        )
        .unwrap();
    assert_eq!(exit["exitCode"], 3);
    let output = bridge
        .handle_request("terminal/output", &json!({"terminalId": terminal_id}))
        .unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(text.contains("hello"), "{output}");
    assert!(text.contains("err"), "{output}");
    assert_eq!(output["truncated"], false);
    assert_eq!(output["exitStatus"]["exitCode"], 3);
    assert_eq!(
        bridge
            .handle_request("terminal/release", &json!({"terminalId": terminal_id}))
            .unwrap(),
        Value::Null
    );
    assert!(bridge.is_empty());
    // Released ids fail closed.
    let missing = bridge
        .handle_request("terminal/output", &json!({"terminalId": terminal_id}))
        .unwrap_err();
    assert_eq!(missing.code, -32602);

    // Output is bounded and reports truncation without dropping the process.
    let created = bridge
        .handle_request("terminal/create", &long_output())
        .unwrap();
    let terminal_id = created["terminalId"].as_str().unwrap();
    bridge
        .handle_request(
            "terminal/wait_for_exit",
            &json!({"terminalId": terminal_id, "timeoutMs": 5000}),
        )
        .unwrap();
    let output = bridge
        .handle_request("terminal/output", &json!({"terminalId": terminal_id}))
        .unwrap();
    assert_eq!(output["truncated"], true);
    assert!(output["output"].as_str().unwrap().len() <= 8, "{output}");
    bridge
        .handle_request("terminal/release", &json!({"terminalId": terminal_id}))
        .unwrap();

    // cwd must be absolute and confined; env loader hooks are refused.
    let outside_create = json!({
        "command": "sh",
        "args": ["-c", "true"],
        "cwd": outside.to_string_lossy(),
    });
    let error = bridge
        .handle_request("terminal/create", &outside_create)
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(error.message.contains("outside the session cwd"));
    let relative = bridge
        .handle_request("terminal/create", &json!({"command": "sh", "cwd": "sub"}))
        .unwrap_err();
    assert_eq!(relative.code, -32602);
    let denied_env = bridge
        .handle_request(
            "terminal/create",
            &json!({
                "command": "sh",
                "args": ["-c", "true"],
                "env": [{"name": "LD_PRELOAD", "value": "/tmp/evil.so"}],
            }),
        )
        .unwrap_err();
    assert_eq!(denied_env.code, -32602);
    assert!(denied_env.message.contains("LD_PRELOAD"));
    assert!(!denied_env.message.contains("/tmp/evil.so"));
    let bad_params = bridge
        .handle_request("terminal/create", &json!({}))
        .unwrap_err();
    assert_eq!(bad_params.code, -32602);
    let unsupported = bridge
        .handle_request("terminal/bogus", &json!({}))
        .unwrap_err();
    assert_eq!(unsupported.code, -32601);
    assert_eq!(unsupported.data.unwrap()["kind"], "unsupported_method");
}

#[test]
fn terminal_bridge_kills_reaps_and_enforces_concurrency_cap() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = TerminalBridge::new(dir.path())
        .unwrap()
        .with_max_terminals(2);
    let first = bridge
        .handle_request("terminal/create", &long_running())
        .unwrap()["terminalId"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = bridge
        .handle_request("terminal/create", &long_running())
        .unwrap()["terminalId"]
        .as_str()
        .unwrap()
        .to_owned();
    let limit = bridge
        .handle_request("terminal/create", &long_running())
        .unwrap_err();
    assert_eq!(limit.code, -32000);
    assert!(limit.message.contains("at most 2"));

    bridge
        .handle_request("terminal/kill", &json!({"terminalId": first}))
        .unwrap();
    let exit = bridge
        .handle_request(
            "terminal/wait_for_exit",
            &json!({"terminalId": first, "timeoutMs": 5000}),
        )
        .unwrap();
    assert!(
        exit["exitCode"].as_i64().is_some_and(|code| code != 0) || exit["signal"].is_string(),
        "{exit}"
    );
    assert_eq!(bridge.len(), 2);
    // Releasing a still-running terminal kills and reaps it, leaving no tracked state.
    bridge
        .handle_request("terminal/release", &json!({"terminalId": second}))
        .unwrap();
    bridge
        .handle_request("terminal/release", &json!({"terminalId": first}))
        .unwrap();
    assert!(bridge.is_empty());
}

#[cfg(unix)]
fn unix_pid_is_running(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match output {
        Ok(output) if output.status.success() => {
            let stat = String::from_utf8_lossy(&output.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
        _ => false,
    }
}

#[cfg(unix)]
#[test]
fn terminal_release_kills_descendant_process_group_tree() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = TerminalBridge::new(dir.path()).unwrap();
    let pid_file = dir.path().join("child.pid");
    let script = format!(
        "sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; wait",
        pid_file.to_string_lossy().replace('\'', "'\\''")
    );
    let created = bridge
        .handle_request(
            "terminal/create",
            &json!({"command": "sh", "args": ["-c", script]}),
        )
        .unwrap();
    let terminal_id = created["terminalId"].as_str().unwrap().to_owned();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let child_pid = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "shell did not report background child pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        unix_pid_is_running(child_pid),
        "background child should start"
    );
    bridge
        .handle_request("terminal/release", &json!({"terminalId": terminal_id}))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while unix_pid_is_running(child_pid) {
        if std::time::Instant::now() >= deadline {
            let _ = std::process::Command::new("kill")
                .args(["-9", &child_pid.to_string()])
                .status();
            panic!("descendant process {child_pid} survived terminal/release");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(bridge.is_empty());
}

#[test]
fn client_capability_handler_gates_terminal_and_preserves_fs_and_permission() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let file = workspace.join("note.txt");
    std::fs::write(&file, "hello").unwrap();
    let bridge = TerminalBridge::new(&workspace).unwrap();

    let capability = ClientCapabilities::all();
    let params = capability.initialize_params("fake-client", "1.2.3");
    assert_eq!(params["protocolVersion"], 1);
    assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], true);
    assert_eq!(params["clientCapabilities"]["fs"]["writeTextFile"], true);
    assert_eq!(params["clientCapabilities"]["terminal"], true);
    assert_eq!(params["clientInfo"]["name"], "fake-client");

    let permission = handle_server_request_with_capabilities(
        "session/request_permission",
        &json!({"sessionId": "s1", "toolCall": {"toolCallId": "tc1"}, "options": []}),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap();
    assert_eq!(permission["outcome"]["outcome"], "cancelled");
    let read = handle_server_request_with_capabilities(
        "fs/read_text_file",
        &json!({"path": file.to_string_lossy()}),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap();
    assert_eq!(read["content"], "hello");

    let created = handle_server_request_with_capabilities(
        "terminal/create",
        &echo_exit(0),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap();
    let terminal_id = created["terminalId"].as_str().unwrap();
    let exit = handle_server_request_with_capabilities(
        "terminal/wait_for_exit",
        &json!({"terminalId": terminal_id, "timeoutMs": 5000}),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap();
    assert_eq!(exit["exitCode"], 0);
    handle_server_request_with_capabilities(
        "terminal/release",
        &json!({"terminalId": terminal_id}),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap();

    // No terminal bridge: typed fail-closed error; legacy helper keeps the same -32601 contract.
    let unavailable = handle_server_request_with_capabilities(
        "terminal/create",
        &echo_exit(0),
        &workspace,
        true,
        None,
    )
    .unwrap_err();
    assert_eq!(unavailable.code, -32601);
    assert_eq!(unavailable.data.unwrap()["kind"], "terminal_unavailable");
    let legacy =
        handle_server_request("terminal/create", &json!({}), &workspace, true).unwrap_err();
    assert_eq!(legacy.code, -32601);
    assert_eq!(legacy.data.unwrap()["kind"], "terminal_unavailable");

    let unsupported = handle_server_request_with_capabilities(
        "bogus/method",
        &json!({}),
        &workspace,
        true,
        Some(&bridge),
    )
    .unwrap_err();
    assert_eq!(unsupported.code, -32601);
    let data = unsupported.data.unwrap();
    assert_eq!(data["kind"], "unsupported_method");
    assert_eq!(data["method"], "bogus/method");
    assert_eq!(data["surface"], "client");
}

#[test]
fn client_projection_collects_streamed_tools_commands_modes_config_and_relay_events() {
    let mut reply = StreamedReply::default();
    assert!(observe_session_update(
        "session/update",
        &json!({
            "sessionId": "s",
            "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Hi "}}
        }),
        &mut reply
    ));
    assert!(observe_session_update(
        "session/update",
        &json!({
            "sessionId": "s",
            "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "think"}}
        }),
        &mut reply
    ));
    assert_eq!(reply.text, "Hi ");
    assert_eq!(reply.reasoning, "think");

    let mut projection = SessionUpdateProjection::new();
    for update in [
        json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Hello "}}),
        json!({"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "world"}}),
        json!({"sessionUpdate": "agent_thought_chunk", "messageId": "m1", "content": {"type": "text", "text": "hmm"}}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "Run", "kind": "execute", "status": "in_progress"}),
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "ok"}}]
        }),
        json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [{"name": "help", "description": "List"}]
        }),
        json!({"sessionUpdate": "current_mode_update", "currentModeId": "accept_edits"}),
        json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{"id": "model", "currentValue": "fake:model"}]
        }),
        json!({"sessionUpdate": "session_info_update", "title": "Chat", "updatedAt": "2026-01-01T00:00:00Z"}),
        json!({"sessionUpdate": "plan", "entries": [{"content": "step", "status": "in_progress", "priority": "medium"}]}),
        json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "ask"}}),
        json!({"sessionUpdate": "usage_update", "size": 1000, "used": 250}),
    ] {
        assert!(projection.observe(
            "session/update",
            &json!({"sessionId": "s", "update": update})
        ));
    }
    assert_eq!(projection.text, "Hello world");
    assert_eq!(projection.reasoning, "hmm");
    assert_eq!(projection.last_message_id.as_deref(), Some("m1"));
    let tool = projection.tool_calls.get("tc-1").unwrap();
    assert_eq!(tool.title.as_deref(), Some("Run"));
    assert_eq!(tool.kind.as_deref(), Some("execute"));
    assert_eq!(tool.status.as_deref(), Some("completed"));
    assert_eq!(tool.content_text, "ok");
    assert_eq!(projection.available_commands[0]["name"], "help");
    assert_eq!(projection.current_mode_id.as_deref(), Some("accept_edits"));
    assert_eq!(projection.config_options[0]["id"], "model");
    assert_eq!(projection.title.as_deref(), Some("Chat"));
    assert_eq!(
        projection.updated_at.as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(projection.plan_entries[0]["content"], "step");
    assert_eq!(projection.user_text, "ask");
    assert_eq!(projection.usage.as_ref().unwrap()["used"], 250);

    assert!(projection.observe_notification(
        "session/replay_gap",
        &json!({"sessionId": "s", "reason": "evicted"})
    ));
    assert!(projection.observe_notification("session/ended", &json!({"sessionId": "s"})));
    assert!(!projection.observe_notification("unrelated", &json!({})));
    assert!(
        projection
            .update_kinds
            .contains(&"session/replay_gap".to_owned())
    );
    assert_eq!(
        projection.update_kinds.last().map(String::as_str),
        Some("session/ended")
    );
}

#[test]
fn protocol_errors_carry_stable_typed_data() {
    let server = acp_method_not_found("session/unknown");
    assert_eq!(server.code, -32601);
    assert_eq!(server.data.unwrap()["kind"], "unsupported_method");
    let client = acp_client_method_not_found("terminal/create");
    assert_eq!(client.code, -32601);
    let data = client.data.unwrap();
    assert_eq!(data["kind"], "unsupported_method");
    assert_eq!(data["surface"], "client");
    let busy = acp_session_busy("session_busy: wait");
    assert_eq!(busy.code, -32000);
    assert_eq!(busy.data.unwrap()["kind"], "session_busy");
}
