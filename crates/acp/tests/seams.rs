#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io;

use hermes_acp::bridge::{
    extract_tool_calls_from_text, format_messages_as_prompt, render_tool_bridge_sections,
    tool_specs_from_openai_tools,
};
use hermes_acp::client::{StreamedReply, handle_server_request, observe_session_update};
use hermes_acp::content::normalize_prompt_blocks;
use hermes_acp::fs::{FsBridge, handle_fs_request};
use hermes_acp::logging::redact_log_line;
use serde_json::{Value, json};

#[test]
fn fs_bridge_confines_reads_redacts_secrets_and_slices_lines() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "OUTSIDE-SECRET-5512").unwrap();
    let inside = workspace.join("note.txt");
    std::fs::write(&inside, "line1\nline2\nline3\n").unwrap();
    let secret = workspace.join("config.env");
    std::fs::write(&secret, "OPENAI_API_KEY=sk-proj-abc123def456ghi789jkl012\n").unwrap();
    let non_ascii = workspace.join("note.md");
    std::fs::write(&non_ascii, "\u{feff}# 中文标题\nem dash — here\n").unwrap();

    let bridge = FsBridge::new(&workspace).unwrap();
    let read = |path: &std::path::Path| {
        bridge.read_text_file(json!({"path": path.to_string_lossy()}).as_object().unwrap())
    };

    assert_eq!(read(&inside).unwrap()["content"], "line1\nline2\nline3\n");
    let sliced = bridge
        .read_text_file(
            json!({"path": inside.to_string_lossy(), "line": 2, "limit": 1})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(sliced["content"], "line2\n");
    assert_eq!(
        read(&non_ascii).unwrap()["content"],
        "# 中文标题\nem dash — here\n"
    );
    let redacted = read(&secret).unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(redacted.contains("OPENAI_API_KEY="));
    assert!(!redacted.contains("abc123def456"));

    // Missing files read as empty (upstream fs/read_text_file contract).
    let missing = read(&workspace.join("missing.txt")).unwrap();
    assert_eq!(missing["content"], "");

    // Paths outside cwd, traversal and relative paths are refused without leaking content.
    let missing_outside = dir.path().join("missing-outside.txt");
    let missing_outside_error = read(&missing_outside).unwrap_err().to_string();
    assert!(
        missing_outside_error.contains("outside the session cwd"),
        "{missing_outside_error}"
    );
    let outside_response = read(&outside).unwrap_err().to_string();
    assert!(outside_response.contains("outside the session cwd"));
    assert!(!outside_response.contains("OUTSIDE-SECRET"));
    let escape = workspace.join("..").join("outside.txt");
    assert!(read(&escape).is_err());
    let relative = bridge.read_text_file(json!({"path": "note.txt"}).as_object().unwrap());
    assert!(relative.is_err());

    #[cfg(unix)]
    {
        let link = workspace.join("inside-looking.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let response = read(&link).unwrap_err().to_string();
        assert!(response.contains("outside the session cwd"));
        assert!(!response.contains("OUTSIDE-SECRET"));
    }
}

#[test]
fn fs_bridge_writes_confine_safe_root_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let safe_root = dir.path().join("safe");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&safe_root).unwrap();
    let bridge = FsBridge::new(&workspace).unwrap();

    let target = workspace.join("sub").join("out.txt");
    bridge
        .write_text_file(
            json!({"path": target.to_string_lossy(), "content": "written"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "written");

    let outside = dir.path().join("outside.txt");
    let result = bridge.write_text_file(
        json!({"path": outside.to_string_lossy(), "content": "pwned"})
            .as_object()
            .unwrap(),
    );
    assert!(result.is_err());
    assert!(!outside.exists());

    let relative = bridge.write_text_file(
        json!({"path": "relative.txt", "content": "no"})
            .as_object()
            .unwrap(),
    );
    assert!(relative.is_err());

    let safe_bridge = FsBridge::new(dir.path())
        .unwrap()
        .with_write_safe_root(Some(safe_root.clone()));
    let outside_safe = dir.path().join("not-safe").join("file.txt");
    let result = safe_bridge
        .write_text_file(
            json!({"path": outside_safe.to_string_lossy(), "content": "no"})
                .as_object()
                .unwrap(),
        )
        .unwrap_err()
        .to_string();
    assert!(result.contains("HERMES_WRITE_SAFE_ROOT"));
    let safe_target = safe_root.join("inside.txt");
    safe_bridge
        .write_text_file(
            json!({"path": safe_target.to_string_lossy(), "content": "safe"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(std::fs::read_to_string(&safe_target).unwrap(), "safe");

    for denied in [".env", "AGENTS.md"] {
        let path = workspace.join(denied);
        assert!(
            bridge
                .write_text_file(
                    json!({"path": path.to_string_lossy(), "content": "x"})
                        .as_object()
                        .unwrap(),
                )
                .is_err()
        );
        assert!(!path.exists());
    }
    let approval = FsBridge::new(&workspace)
        .unwrap()
        .require_write_approval(true);
    let path = workspace.join("needs-approval.txt");
    let error = approval
        .write_text_file(
            json!({"path": path.to_string_lossy(), "content": "x"})
                .as_object()
                .unwrap(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("interactive approval"));
    assert!(!path.exists());

    let nul = workspace.join("nul.txt");
    assert!(
        bridge
            .write_text_file(
                json!({"path": nul.to_string_lossy(), "content": "a\u{0}b"})
                    .as_object()
                    .unwrap(),
            )
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn fs_bridge_refuses_write_through_symlink_outside_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let link = workspace.join("linked");
    std::os::unix::fs::symlink(&outside_dir, &link).unwrap();
    let bridge = FsBridge::new(&workspace).unwrap();
    let target = link.join("escape.txt");
    assert!(
        bridge
            .write_text_file(
                json!({"path": target.to_string_lossy(), "content": "pwned"})
                    .as_object()
                    .unwrap(),
            )
            .is_err()
    );
    assert!(!outside_dir.join("escape.txt").exists());
}

#[test]
fn acp_client_request_handler_enforces_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let file = workspace.join("note.txt");
    std::fs::write(&file, "hello").unwrap();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "OUTSIDE").unwrap();

    let permission = handle_server_request(
        "session/request_permission",
        &json!({"sessionId": "s1", "toolCall": {"toolCallId": "tc1"}, "options": []}),
        &workspace,
        true,
    )
    .unwrap();
    assert_eq!(permission["outcome"]["outcome"], "cancelled");

    let read = handle_server_request(
        "fs/read_text_file",
        &json!({"path": file.to_string_lossy()}),
        &workspace,
        true,
    )
    .unwrap();
    assert_eq!(read["content"], "hello");

    let outside_error = handle_server_request(
        "fs/read_text_file",
        &json!({"path": outside.to_string_lossy()}),
        &workspace,
        true,
    )
    .unwrap_err();
    assert_eq!(outside_error.code, -32602);
    assert!(!outside_error.message.contains("OUTSIDE"));

    let written = handle_server_request(
        "fs/write_text_file",
        &json!({"path": workspace.join("new.txt").to_string_lossy(), "content": "ok"}),
        &workspace,
        true,
    )
    .unwrap();
    assert_eq!(written, Value::Null);
    assert_eq!(
        std::fs::read_to_string(workspace.join("new.txt")).unwrap(),
        "ok"
    );

    let no_fs = handle_server_request(
        "fs/read_text_file",
        &json!({"path": file.to_string_lossy()}),
        &workspace,
        false,
    )
    .unwrap_err();
    assert_eq!(no_fs.code, -32601);
    let unknown =
        handle_server_request("terminal/create", &json!({}), &workspace, true).unwrap_err();
    assert_eq!(unknown.code, -32601);

    // Direct helper agrees with the handler.
    assert!(
        handle_fs_request(
            "fs/read_text_file",
            &json!({"path": file.to_string_lossy()}),
            &workspace,
            true
        )
        .is_ok()
    );
}

#[test]
fn client_stream_collector_reads_text_and_reasoning_chunks() {
    let mut reply = StreamedReply::default();
    assert!(observe_session_update(
        "session/update",
        &json!({
            "sessionId": "s",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello "}}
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
    assert!(!observe_session_update("other", &json!({}), &mut reply));
    assert_eq!(reply.text, "Hello ");
    assert_eq!(reply.reasoning, "think");
}

#[test]
fn bridge_renders_tool_schemas_and_parses_tool_calls() {
    let tools = json!([
        {"type": "function", "function": {"name": "memory", "description": "d1", "parameters": {"a": 1}}},
        {"type": "function", "function": {"name": "read_file", "description": "d2", "parameters": {}}},
        "junk",
        null,
        {"function": null},
        {"function": {"name": "  "}},
    ]);
    let specs = tool_specs_from_openai_tools(Some(&tools), None);
    assert_eq!(
        specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect::<Vec<_>>(),
        vec!["memory", "read_file"]
    );
    assert_eq!(specs[0].description, "d1");
    assert_eq!(specs[0].parameters, json!({"a": 1}));
    let allow = HashSet::from(["memory".to_owned()]);
    let allowed = tool_specs_from_openai_tools(Some(&tools), Some(&allow));
    assert_eq!(allowed.len(), 1);
    assert!(tool_specs_from_openai_tools(Some(&tools), Some(&HashSet::new())).is_empty());

    let sections =
        render_tool_bridge_sections(Some(&tools), Some(&json!({"type": "function"})), None);
    assert_eq!(sections.len(), 2);
    assert!(sections[0].contains("<tool_call>"));
    let payload: Value = serde_json::from_str(sections[0].split_once('\n').unwrap().1).unwrap();
    assert_eq!(payload[0]["name"], "memory");
    assert!(sections[1].starts_with("Tool choice hint:"));
    assert!(render_tool_bridge_sections(None, None, None).is_empty());
    assert!(render_tool_bridge_sections(Some(&json!([{"function": {}}])), None, None).is_empty());

    let (calls, cleaned) = extract_tool_calls_from_text(
        "Sure.\n<tool_call>{\"id\": \"c1\", \"type\": \"function\", \"function\": {\"name\": \"memory\", \"arguments\": \"{\\\"action\\\": \\\"add\\\"}\"}}</tool_call>\nDone.",
    );
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "c1");
    assert_eq!(calls[0].name, "memory");
    assert_eq!(calls[0].arguments_value(), json!({"action": "add"}));
    assert_eq!(cleaned, "Sure.\nDone.");

    let multiple = "".to_owned()
        + &(0..3)
            .map(|index| {
                format!(
                    "<tool_call>{{\"id\": \"c{index}\", \"type\": \"function\", \"function\": {{\"name\": \"todo\", \"arguments\": \"{{}}\"}}}}</tool_call>"
                )
            })
            .collect::<String>();
    let (calls, cleaned) = extract_tool_calls_from_text(&multiple);
    assert_eq!(
        calls
            .iter()
            .map(|call| call.id.as_str())
            .collect::<Vec<_>>(),
        vec!["c0", "c1", "c2"]
    );
    assert_eq!(cleaned, "");

    let (calls, _) = extract_tool_calls_from_text(
        "<tool_call>{\"type\": \"function\", \"function\": {\"name\": \"todo\", \"arguments\": {\"op\": \"list\"}}}</tool_call>",
    );
    assert_eq!(calls[0].id, "acp_call_1");
    assert_eq!(calls[0].arguments, "{\"op\":\"list\"}");

    let bare = "{\"id\": \"c9\", \"type\": \"function\", \"function\": {\"name\": \"memory\", \"arguments\": \"{}\"}}";
    let (calls, cleaned) = extract_tool_calls_from_text(&format!("before {bare} after"));
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "c9");
    assert_eq!(cleaned, "before\nafter");
    let both = format!("<tool_call>{bare}</tool_call> and {bare}");
    let (calls, _) = extract_tool_calls_from_text(&both);
    assert_eq!(calls.len(), 1);

    assert_eq!(
        extract_tool_calls_from_text(""),
        (Vec::new(), String::new())
    );
    let (calls, cleaned) = extract_tool_calls_from_text("<tool_call>{not json}</tool_call>plain");
    assert!(calls.is_empty());
    assert_eq!(cleaned, "plain");
    let (calls, cleaned) =
        extract_tool_calls_from_text("<tool_call>{\"function\": 5}</tool_call>hi");
    assert!(calls.is_empty());
    assert_eq!(cleaned, "hi");
}

#[test]
fn bridge_formats_messages_as_prompt() {
    let tools = json!([
        {"type": "function", "function": {"name": "memory", "description": "d1", "parameters": {}}}
    ]);
    let prompt = format_messages_as_prompt(
        &[
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
        ],
        Some(&tools),
        None,
        None,
    );
    assert!(prompt.contains("You are being used as the active ACP agent backend for Hermes."));
    assert!(prompt.contains("<tool_call>{...}</tool_call>"));
    assert!(prompt.contains("\"name\":\"memory\""));
    assert!(prompt.contains("System:\nsys"));
    assert!(prompt.contains("User:\nhi"));
    assert!(prompt.ends_with("Continue the conversation from the latest user request."));
}

#[test]
fn logging_redacts_credentials() {
    let line = redact_log_line(
        "request failed: OPENROUTER_API_KEY=sk-proj-AbCdEf1234567890SecretValue999",
    );
    assert!(line.contains("OPENROUTER_API_KEY="));
    assert!(!line.contains("AbCdEf1234567890SecretValue999"));
    let io_error = io::Error::other("x");
    assert_eq!(io_error.kind(), io::ErrorKind::Other);
}

#[test]
fn image_block_with_declared_supported_mime_keeps_openai_shape() {
    let normalized = normalize_prompt_blocks(
        &json!([
            {"type": "text", "text": "What is in this image?"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}
        ]),
        None,
    )
    .unwrap();
    assert_eq!(
        normalized.openai_content(),
        json!([
            {"type": "text", "text": "What is in this image?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}}
        ])
    );
    let text_only =
        normalize_prompt_blocks(&json!([{"type": "text", "text": "/help"}]), None).unwrap();
    assert_eq!(
        text_only.openai_content(),
        Value::String("/help".to_owned())
    );
}
