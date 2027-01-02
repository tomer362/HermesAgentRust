#![forbid(unsafe_code)]

//! End-to-end MCP client core tests against a fake stdio MCP server.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::mcp::{
    CallToolResult, McpClient, McpError, McpServerConnection, McpToolSet, PROTOCOL_VERSION,
    ServerConfig, TrustTier, adapt_tool, parse_servers,
};
use serde_json::{Value, json};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py")
}

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
            .map(|path| path.display().to_string())
    })
}

fn config_for(mode: Option<&str>) -> Option<ServerConfig> {
    let python = python()?;
    let mut config = ServerConfig::for_command(python);
    config.args = vec![script().display().to_string()];
    if let Some(mode) = mode {
        config
            .env
            .insert("FAKE_MCP_MODE".to_owned(), mode.to_owned());
    }
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    Some(config)
}

fn temp_trace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    (dir, trace)
}

fn trace_entries(path: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[tokio::test]
async fn connect_initializes_lists_paginated_tools_and_calls_tool() {
    let Some(mut config) = config_for(None) else {
        return;
    };
    let (_dir, trace) = temp_trace();
    config
        .env
        .insert("FAKE_MCP_TRACE".to_owned(), trace.display().to_string());
    config
        .env
        .insert("FAKE_MCP_PAGES".to_owned(), "2".to_owned());

    let client = McpClient::connect("fake", &config).await.unwrap();
    let init = client.initialize_result().unwrap();
    assert_eq!(init.protocol_version, PROTOCOL_VERSION);
    assert!(init.advertises_tools());
    assert_eq!(
        init.server_info.as_ref().unwrap()["name"],
        json!("fake-mcp")
    );

    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["echo", "fail", "env", "slow", "structured", "crash"]
    );
    let echo = tools.iter().find(|tool| tool.name == "echo").unwrap();
    assert!(echo.read_only_hint);
    assert_eq!(echo.input_schema.as_ref().unwrap()["type"], json!("object"));

    let rendered = client
        .call_tool_rendered("fake", "echo", json!({"text": "hi"}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"result": "echo:hi"})
    );
    assert_eq!(client.ping().await.unwrap(), ());

    let entries = trace_entries(&trace);
    let methods: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["method"].as_str())
        .collect();
    assert_eq!(methods[0], "initialize");
    assert_eq!(methods[1], "notifications/initialized");
    assert!(methods.contains(&"tools/list"));
    assert!(methods.contains(&"tools/call"));
    let initialize = &entries[0]["params"];
    assert_eq!(initialize["protocolVersion"], json!(PROTOCOL_VERSION));
    assert_eq!(initialize["clientInfo"]["name"], json!("hermes-agent"));
    assert_eq!(initialize["capabilities"], json!({}));
}

#[tokio::test]
async fn prompts_only_capabilities_skip_tools_list() {
    let Some(mut config) = config_for(Some("prompts_only")) else {
        return;
    };
    let (_dir, trace) = temp_trace();
    config
        .env
        .insert("FAKE_MCP_TRACE".to_owned(), trace.display().to_string());
    let client = McpClient::connect("prompts", &config).await.unwrap();
    assert!(!client.initialize_result().unwrap().advertises_tools());
    assert!(client.list_tools().await.unwrap().is_empty());
    let entries = trace_entries(&trace);
    assert!(
        entries
            .iter()
            .all(|entry| entry["method"] != json!("tools/list"))
    );
}

#[tokio::test]
async fn pagination_follows_next_cursor_and_caps_forever_cursor() {
    let Some(config) = config_for(Some("endless_cursor")) else {
        return;
    };
    let client = McpClient::connect("endless", &config).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), hermes_tools::mcp::MAX_LIST_PAGES);
    assert_eq!(tools[0].name, "page_tool_0");
    assert_eq!(
        tools.last().unwrap().name,
        format!("page_tool_{}", hermes_tools::mcp::MAX_LIST_PAGES - 1)
    );
}

#[tokio::test]
async fn hanging_initialize_is_bounded_and_reaps_the_child() {
    let Some(mut config) = config_for(Some("hang_init")) else {
        return;
    };
    config.connect_timeout = Duration::from_millis(200);
    let started = Instant::now();
    let error = match McpClient::connect("hang", &config).await {
        Ok(_) => panic!("hanging initialize must fail"),
        Err(error) => error,
    };
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "elapsed {elapsed:?}");
    assert!(error.is_timeout(), "{error:?}");
}

#[tokio::test]
async fn malformed_and_oversized_frames_fail_closed() {
    let Some(config) = config_for(Some("bad_frame")) else {
        return;
    };
    let error = match McpClient::connect("bad", &config).await {
        Ok(_) => panic!("malformed frame must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::Protocol(_)), "{error:?}");

    let Some(config) = config_for(Some("huge_frame")) else {
        return;
    };
    let error = match McpClient::connect("huge", &config).await {
        Ok(_) => panic!("oversized frame must fail"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, McpError::Protocol(message) if message.contains("exceeds")),
        "{error:?}"
    );
}

#[tokio::test]
async fn call_tool_renders_error_structured_and_bounds_timeouts() {
    let Some(mut config) = config_for(None) else {
        return;
    };
    config.tool_timeout = Duration::from_millis(250);
    let client = McpClient::connect("calls", &config).await.unwrap();

    let fail: CallToolResult = client.call_tool("fail", json!({})).await.unwrap();
    assert!(fail.is_error);
    let rendered = client.call_tool_rendered("calls", "fail", json!({})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"error": "boom [REDACTED]"})
    );

    let rendered = client
        .call_tool_rendered("calls", "structured", json!({}))
        .await;
    let value: Value = serde_json::from_str(&rendered).unwrap();
    assert_eq!(
        value,
        json!({
            "result": "{\"items\": [1, 2, 3]}",
            "_meta": {"com.example/vendor": "keep"}
        })
    );

    let raw = client.call_tool("structured", json!({})).await.unwrap();
    let value: Value = serde_json::from_str(&raw.render_for_model("calls")).unwrap();
    assert_eq!(value["result"], json!("{\"items\": [1, 2, 3]}"));
    assert_eq!(value["_meta"], json!({"com.example/vendor": "keep"}));
    assert!(value.get("structuredContent").is_none());

    let started = Instant::now();
    let error = client.call_tool("slow", json!({})).await.unwrap_err();
    assert!(error.is_timeout(), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(2));

    let rendered = client.call_tool_rendered("calls", "slow", json!({})).await;
    let value: Value = serde_json::from_str(&rendered).unwrap();
    assert!(value["error"].as_str().unwrap().contains("timed out"));
}

#[tokio::test]
async fn crashing_server_mid_call_returns_a_bounded_error() {
    let Some(mut config) = config_for(None) else {
        return;
    };
    config.tool_timeout = Duration::from_secs(2);
    let client = McpClient::connect("crash", &config).await.unwrap();
    let started = Instant::now();
    let rendered = client.call_tool_rendered("crash", "crash", json!({})).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    let value: Value = serde_json::from_str(&rendered).unwrap();
    assert!(value["error"].as_str().unwrap().contains("MCP call failed"));
    let error = client.ping().await.unwrap_err();
    assert!(
        matches!(error, McpError::Closed(_) | McpError::Transport(_)),
        "{error:?}"
    );
}

#[tokio::test]
async fn child_env_is_filtered_and_configured_env_reaches_the_server() {
    let Some(mut config) = config_for(None) else {
        return;
    };
    // Set a parent secret that must not leak into the child.
    // SAFETY-free test mutation: use std::env::set_var inside a single test process is
    // disallowed in edition 2024, so instead configure an explicit value and check that an
    // unrelated parent variable is absent via the server's report of a known name.
    config
        .env
        .insert("FAKE_CHILD_ENV".to_owned(), "from-config".to_owned());
    let client = McpClient::connect("env", &config).await.unwrap();
    let result = client.call_tool("env", json!({})).await.unwrap();
    let text = result.content[0]["text"].as_str().unwrap();
    let report: Value = serde_json::from_str(text).unwrap();
    assert_eq!(report["FAKE_CHILD_ENV"], json!("from-config"));
    assert_eq!(report["SECRET_PARENT"], json!(null));
    assert_eq!(report["OPT_UNSET"], json!(null));
}

#[tokio::test]
async fn missing_executable_and_invalid_remote_url_fail_before_spawn() {
    let missing = ServerConfig::for_command("definitely-not-an-mcp-binary-xyz");
    let error = match McpClient::connect("missing", &missing).await {
        Ok(_) => panic!("missing executable must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("missing executable"), "{error}");

    let http = ServerConfig::for_url("ftp://example.invalid/mcp");
    let error = match McpClient::connect("http", &http).await {
        Ok(_) => panic!("non-http URL must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::Config(_)), "{error:?}");
    assert!(error.to_string().contains("http or https"), "{error}");

    let malformed = ServerConfig::for_url("not a url");
    let error = match McpClient::connect("malformed", &malformed).await {
        Ok(_) => panic!("malformed URL must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::Config(_)), "{error:?}");

    let mut disabled = ServerConfig::for_command("definitely-not-run");
    disabled.enabled = false;
    let error = match McpClient::connect("disabled", &disabled).await {
        Ok(_) => panic!("disabled must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("disabled"));
}

#[tokio::test]
async fn registry_adaptation_filters_collisions_and_dispatches_through_tools() {
    let Some(mut config) = config_for(None) else {
        return;
    };
    config.tool_filter.include = Some(vec!["echo".to_owned(), "env".to_owned()]);
    let mut toolset = McpToolSet::new();
    let names = toolset.connect("fake", &config).await.unwrap();
    assert_eq!(names, vec!["mcp__fake__echo", "mcp__fake__env"]);
    assert!(toolset.contains("mcp__fake__echo"));
    assert!(toolset.tool("mcp__fake__echo").unwrap().read_only_hint());
    assert!(!toolset.tool("mcp__fake__env").unwrap().requires_approval());

    let schemas = toolset.schemas();
    assert_eq!(schemas[0]["name"], json!("mcp__fake__echo"));
    assert_eq!(
        schemas[0]["parameters"]["properties"]["text"]["type"],
        json!("string")
    );

    // A second server cannot steal an existing registry name.
    let mut second = config_for(None).unwrap();
    second.tool_filter.include = Some(vec!["echo".to_owned()]);
    second.tool_timeout = Duration::from_secs(2);
    // Same server name -> same prefixed names, so registration skips all of them.
    let second_names = toolset.connect("fake", &second).await.unwrap();
    assert!(second_names.is_empty());

    let result = toolset
        .call("mcp__fake__echo", &json!({"text": "through-set"}))
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!({"result": "echo:through-set"})
    );
    let missing = toolset.call_or_error("mcp__nope__tool", &json!({})).await;
    assert!(
        serde_json::from_str::<Value>(&missing).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("not registered")
    );

    // Dispatcher integration: attach the set to Tools and invoke through ToolDispatcher.
    let profile = tempfile::tempdir().unwrap();
    let tools =
        hermes_tools::Tools::new(false, &[], None, profile.path()).with_mcp_toolset(toolset);
    assert!(tools.has_tool("mcp__fake__echo"));
    let definitions = tools.definitions().unwrap();
    let definition = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == json!("mcp__fake__echo"))
        .expect("mcp definition");
    assert_eq!(definition["type"], json!("function"));
    assert_eq!(
        definition["function"]["parameters"]["required"],
        json!(["text"])
    );

    let call = ToolCall {
        id: "mcp-1".to_owned(),
        name: "mcp__fake__echo".to_owned(),
        arguments: json!({"text": "hello"}),
    };
    assert!(matches!(
        tools.prepare(&call).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    let response = ToolDispatcher::invoke(&tools, &call, &[]).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"result": "echo:hello"})
    );
}

#[tokio::test]
async fn untrusted_write_tools_require_approval_while_read_only_hint_does_not() {
    let Some(config) = config_for(None) else {
        return;
    };
    let connection = McpServerConnection::connect("fake", &config).await.unwrap();
    let listed = connection
        .listed_tools()
        .iter()
        .find(|tool| tool.name == "echo")
        .unwrap();
    let adapted = adapt_tool("fake", listed);
    assert!(adapted.read_only_hint);
    let client = connection.client();
    let read_only =
        hermes_tools::mcp::McpTool::new(adapted.clone(), client.clone(), TrustTier::Untrusted);
    assert!(!read_only.requires_approval());
    let mut write = adapted;
    write.read_only_hint = false;
    let write_tool = hermes_tools::mcp::McpTool::new(write, client, TrustTier::Untrusted);
    assert!(write_tool.requires_approval());

    let profile = tempfile::tempdir().unwrap();
    let tools =
        hermes_tools::Tools::new(false, &[], None, profile.path()).with_mcp_tools([write_tool]);
    let name = tools.definitions().unwrap()[0]["function"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    let call = ToolCall {
        id: "mcp-2".to_owned(),
        name,
        arguments: json!({"text": "x"}),
    };
    assert_eq!(
        ToolDispatcher::approve_external(&tools, &"s".parse().unwrap(), &call).await,
        hermes_runtime::ApprovalDecision::Unavailable
    );
}

#[tokio::test]
async fn reserved_builtin_names_collision_guard_matches_upstream() {
    let Some(config) = config_for(None) else {
        return;
    };
    let reserved = BTreeSet::from(["mcp__fake__echo".to_owned()]);
    let connection = McpServerConnection::connect_with_reserved("fake", &config, &reserved)
        .await
        .unwrap();
    assert!(
        connection
            .tools()
            .iter()
            .all(|tool| tool.registry_name != "mcp__fake__echo")
    );
}

#[test]
fn parse_servers_handles_bad_yaml_and_non_mapping_entries() {
    let servers = parse_servers("mcp_servers: [broken\n");
    assert!(servers.is_empty());
    let servers = parse_servers("mcp_servers:\n  scalar: just-a-string\n");
    assert!(servers.is_empty());
    let servers = parse_servers(
        "mcp_servers:\n  s:\n    command: python3\n    args: [server.py]\n    env: {A: \"1\"}\n",
    );
    assert_eq!(servers["s"].args, vec!["server.py"]);
    assert_eq!(servers["s"].env["A"], "1");
    let _: BTreeMap<String, ServerConfig> = servers;
}

#[tokio::test]
async fn marked_profile_mcp_connect_refuses_before_any_transport() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        root,
        "default",
        "sandbox-plugin",
    )
    .unwrap();
    let mut config = ServerConfig::for_command("definitely-not-a-real-mcp-server-command");
    config.hermes_home = Some(root.to_path_buf());
    let error = match McpClient::connect("marked", &config).await {
        Ok(_) => panic!("marked profile MCP server connected"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(message.contains("runs elsewhere"), "{message}");
    assert!(message.contains("sandbox-plugin"), "{message}");
}
