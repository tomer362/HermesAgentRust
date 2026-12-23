#![forbid(unsafe_code)]

//! Loopback/fake-stdio tests for MCP resources/prompts utility tools, injectable
//! sampling/elicitation, list_changed refresh/cache and the bounded multi-server supervisor.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hermes_tools::mcp::{
    ClientOptions, ElicitationResponse, FnElicitationHandler, FnSamplingHandler,
    McpServerConnection, McpSupervisor, McpToolSet, SamplingResponse, ServerConfig,
    config_fingerprint, get_cached_entry, tools_from_cache_entry,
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
    config.lifecycle.max_initial_connect_retries = 0;
    config.lifecycle.reconnect_backoff_base = Duration::from_millis(5);
    config.lifecycle.reconnect_backoff_max = Duration::from_millis(10);
    Some(config)
}

#[tokio::test]
async fn resources_and_prompts_utilities_follow_capability_and_config_gates() {
    let Some(config) = config_for(Some("full")) else {
        return;
    };
    let mut toolset = McpToolSet::new();
    let names = toolset.connect("full", &config).await.unwrap();
    for expected in [
        "mcp__full__list_resources",
        "mcp__full__read_resource",
        "mcp__full__list_prompts",
        "mcp__full__get_prompt",
    ] {
        assert!(names.contains(&expected.to_owned()), "{names:?}");
        assert!(toolset.contains(expected));
    }
    assert!(
        toolset
            .tool("mcp__full__list_resources")
            .unwrap()
            .is_utility()
    );
    assert!(!toolset.tool("mcp__full__echo").unwrap().is_utility());

    let resources = toolset
        .call("mcp__full__list_resources", &json!({}))
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&resources).unwrap();
    let list = value["resources"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["uri"], json!("files://readme"));
    assert_eq!(list[0]["mimeType"], json!("text/plain"));
    // Invisible metadata is stripped from prose while uri stays exact.
    assert_eq!(list[0]["description"], json!("Project readme"));
    assert_eq!(list[1]["uri"], json!("blob://data.bin"));

    let text = toolset
        .call(
            "mcp__full__read_resource",
            &json!({"uri": "files://readme"}),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"result": "content of files://readme"})
    );
    let blob = toolset
        .call(
            "mcp__full__read_resource",
            &json!({"uri": "blob://data.bin"}),
        )
        .await
        .unwrap();
    assert!(blob.contains("embedded resource received"), "{blob}");

    let missing = toolset
        .call("mcp__full__read_resource", &json!({}))
        .await
        .unwrap();
    assert!(
        serde_json::from_str::<Value>(&missing).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("Missing required parameter 'uri'")
    );

    let prompts = toolset
        .call("mcp__full__list_prompts", &json!({}))
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&prompts).unwrap();
    let prompts = value["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["name"], json!("greet"));
    assert_eq!(prompts[0]["description"], json!("Greeting prompt"));
    assert_eq!(prompts[0]["arguments"][0]["name"], json!("who"));
    assert_eq!(prompts[0]["arguments"][0]["required"], json!(true));

    let prompt = toolset
        .call(
            "mcp__full__get_prompt",
            &json!({"name": "greet", "arguments": {"who": "Ada"}}),
        )
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&prompt).unwrap();
    assert_eq!(value["description"], json!("Prompt greet"));
    assert_eq!(value["messages"][0]["role"], json!("user"));
    assert_eq!(
        value["messages"][0]["content"],
        json!("Hello Ada from greet")
    );

    // Tools-only servers must not get resource/prompt utility stubs.
    let Some(tools_only) = config_for(None) else {
        return;
    };
    let mut only = McpToolSet::new();
    let names = only.connect("plain", &tools_only).await.unwrap();
    assert!(
        names
            .iter()
            .all(|name| !name.ends_with("list_resources") && !name.ends_with("list_prompts")),
        "{names:?}"
    );

    // Per-server config flags disable the family even when advertised.
    let mut filtered = config_for(Some("full")).unwrap();
    filtered.resources_enabled = false;
    let mut disabled = McpToolSet::new();
    let names = disabled.connect("filtered", &filtered).await.unwrap();
    assert!(!names.contains(&"mcp__filtered__list_resources".to_owned()));
    assert!(!names.contains(&"mcp__filtered__read_resource".to_owned()));
    assert!(names.contains(&"mcp__filtered__list_prompts".to_owned()));
    assert!(names.contains(&"mcp__filtered__get_prompt".to_owned()));
}

#[tokio::test]
async fn injected_sampling_and_elicitation_are_safe_and_opt_in() {
    let Some(mut config) = config_for(Some("interactive")) else {
        return;
    };
    let trace_dir = tempfile::tempdir().unwrap();
    let trace = trace_dir.path().join("trace.jsonl");
    config
        .env
        .insert("FAKE_MCP_TRACE".to_owned(), trace.display().to_string());
    let options = ClientOptions {
        sampling: Some(Arc::new(FnSamplingHandler(|request| {
            assert_eq!(request.messages.len(), 1);
            assert_eq!(request.system_prompt.as_deref(), Some("be nice"));
            assert_eq!(request.max_tokens, Some(50));
            Ok(SamplingResponse::text("sampled text", "test-model"))
        }))),
        ..Default::default()
    };
    let options = ClientOptions {
        elicitation: Some(Arc::new(FnElicitationHandler(|request| {
            assert_eq!(request.mode, "form");
            assert!(
                !request.message.contains("secret-value"),
                "{}",
                request.message
            );
            assert!(request.safe_consent_content().is_some());
            Ok(ElicitationResponse::accept(json!({"approved": true})))
        }))),
        ..options
    };
    let connection = McpServerConnection::connect_with_options("interactive", &config, options)
        .await
        .unwrap();
    let initialize = connection.initialize_result().clone();
    assert!(initialize.advertises_tools());
    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let client_caps = &entries[0]["params"]["capabilities"];
    assert_eq!(client_caps["sampling"], json!({}));
    assert_eq!(client_caps["elicitation"], json!({}));

    let sampled = connection
        .client()
        .call_tool_rendered("interactive", "sample", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&sampled).unwrap(),
        json!({"result": "sampled:assistant:test-model:sampled text"})
    );
    let elicited = connection
        .client()
        .call_tool_rendered("interactive", "elicit", json!({}))
        .await;
    let value: Value = serde_json::from_str(&elicited).unwrap();
    let text = value["result"].as_str().unwrap();
    assert!(text.starts_with("elicited:accept:"), "{text}");
    assert!(text.contains("approved"), "{text}");

    let unsupported = connection
        .client()
        .call_tool_rendered("interactive", "unsupported", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&unsupported).unwrap(),
        json!({"result": "unsupported-error:-32601"})
    );

    // Without injected handlers the client advertises neither capability and fails closed.
    let mut plain_config = config_for(Some("interactive")).unwrap();
    let plain_trace_dir = tempfile::tempdir().unwrap();
    let plain_trace = plain_trace_dir.path().join("trace.jsonl");
    plain_config.env.insert(
        "FAKE_MCP_TRACE".to_owned(),
        plain_trace.display().to_string(),
    );
    let plain = McpServerConnection::connect("plain-interactive", &plain_config)
        .await
        .unwrap();
    let plain_entries: Vec<Value> = std::fs::read_to_string(&plain_trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert_eq!(plain_entries[0]["params"]["capabilities"], json!({}));
    let denied = plain
        .client()
        .call_tool_rendered("plain-interactive", "sample", json!({}))
        .await;
    assert!(denied.contains("sample-error:-32601"), "{denied}");
}

#[tokio::test]
async fn supervisor_refreshes_on_list_changed_and_writes_schema_cache() {
    let Some(mut config) = config_for(Some("dynamic")) else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    config.hermes_home = Some(home.path().to_path_buf());
    let supervisor = McpSupervisor::new();
    supervisor.add_server("dynamic", config.clone());
    let results = supervisor.connect_all(2).await;
    assert_eq!(results.len(), 1);
    assert!(results[0].1.is_ok(), "{:?}", results[0].1);

    let server = supervisor.server("dynamic").unwrap();
    let initial = server.snapshot();
    assert_eq!(initial.state, hermes_tools::mcp::SupervisorState::Connected);
    assert_eq!(initial.tools.len(), 2);
    assert_eq!(initial.generation, 1);
    let fingerprint = config_fingerprint(&config);
    let cached = get_cached_entry("dynamic", &fingerprint, Some(home.path())).unwrap();
    assert_eq!(tools_from_cache_entry(&cached).len(), 2);
    assert_eq!(cached["ttl_ms"], json!(60000));
    assert_eq!(cached["cache_scope"], json!("private"));

    let triggered = supervisor
        .call_tool("dynamic", "trigger", json!({}))
        .await
        .unwrap();
    assert_eq!(triggered["result"], json!("triggered:1"));
    let updated = supervisor
        .wait_for("dynamic", Duration::from_secs(3), |snapshot| {
            snapshot
                .tools
                .iter()
                .any(|tool| tool.name == "dynamic_tool")
                && snapshot.generation > initial.generation
        })
        .await;
    assert!(updated, "{:?}", server.snapshot());
    let cached = get_cached_entry("dynamic", &fingerprint, Some(home.path())).unwrap();
    assert!(
        tools_from_cache_entry(&cached)
            .iter()
            .any(|tool| tool.name == "dynamic_tool")
    );
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn supervisor_connects_many_servers_bounded_and_reconnects() {
    let Some(base_config) = config_for(None) else {
        return;
    };
    let supervisor = McpSupervisor::new();
    let mut configs = Vec::new();
    for index in 0..3 {
        let mut config = base_config.clone();
        config.tool_filter.include = Some(vec!["echo".to_owned()]);
        config.env.clear();
        configs.push((format!("srv-{index}"), config));
    }
    for (name, config) in &configs {
        supervisor.add_server(name.clone(), config.clone());
    }
    let results = supervisor.connect_all(1).await;
    assert_eq!(results.len(), 3);
    assert!(
        results.iter().all(|(_, result)| result.is_ok()),
        "{results:?}"
    );
    for (name, _) in &configs {
        let server = supervisor.server(name).unwrap();
        assert!(server.is_connected());
        let value = supervisor
            .call_tool(name, "echo", json!({"text": name}))
            .await
            .unwrap();
        assert_eq!(value["result"], json!(format!("echo:{name}")));
    }

    // Kill one child; supervisor.reconnect respawns it and tool calls work again.
    let _ = supervisor
        .call_tool("srv-1", "crash", json!({}))
        .await
        .unwrap_err();
    supervisor.reconnect("srv-1").await.unwrap();
    let value = supervisor
        .call_tool("srv-1", "echo", json!({"text": "after"}))
        .await
        .unwrap();
    assert_eq!(value["result"], json!("echo:after"));
    assert!(supervisor.server("srv-1").unwrap().generation() >= 2);
    supervisor.shutdown_all().await;
    assert!(supervisor.server("srv-1").is_none());
}

#[tokio::test]
async fn supervisor_discovers_resources_and_prompts() {
    let Some(config) = config_for(Some("full")) else {
        return;
    };
    let supervisor = McpSupervisor::new();
    supervisor.add_server("full-sup", config);
    let results = supervisor.connect_all(1).await;
    assert!(results[0].1.is_ok(), "{results:?}");
    let server = supervisor.server("full-sup").unwrap();
    assert_eq!(server.resources().len(), 2);
    assert_eq!(server.prompts().len(), 2);
    supervisor.shutdown_all().await;
}
