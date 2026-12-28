#![forbid(unsafe_code)]

//! Lazy schema-cache startup: a `lazy: true` server registers cached tools/utilities without
//! spawning, falls back to eager discovery on stale/corrupt caches, and connects on first use.

use std::path::{Path, PathBuf};

use hermes_tools::mcp::{McpSelection, cache_path, session_tools, shutdown_sessions};
use serde_json::{Value, json};

fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py")
}

fn config_for(python: &Path, trace: &Path, lazy: bool) -> String {
    let lazy_line = if lazy { "    lazy: true\n" } else { "" };
    format!(
        "mcp_servers:\n  lazy:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_TRACE: {}\n      FAKE_MCP_MODE: full\n{lazy_line}",
        json!(python),
        json!(script()),
        json!(trace)
    )
}

fn initializations(trace: &Path) -> usize {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == "initialize")
        .count()
}

fn tool<'a>(tools: &'a [hermes_tools::mcp::McpTool], name: &str) -> &'a hermes_tools::mcp::McpTool {
    tools
        .iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| {
            panic!(
                "missing tool {name}: {:?}",
                tools.iter().map(|t| t.name()).collect::<Vec<_>>()
            )
        })
}

#[tokio::test]
async fn lazy_server_registers_from_cache_without_spawning_then_connects_on_first_use() {
    let Some(python) = python() else { return };
    let profile = tempfile::tempdir().unwrap();
    let trace = profile.path().join("trace.jsonl");
    let config_path = profile.path().join("config.yaml");

    // Eager discovery populates the schema cache (tools + resource/prompt utilities).
    std::fs::write(&config_path, config_for(&python, &trace, false)).unwrap();
    let eager = session_tools(profile.path(), &McpSelection::Configured(None)).await;
    assert!(eager.problems.is_empty(), "{:?}", eager.problems);
    assert!(
        eager
            .tools
            .iter()
            .any(|tool| tool.name() == "mcp__lazy__echo")
    );
    assert_eq!(initializations(&trace), 1);
    shutdown_sessions();

    // Same connection fingerprint + lazy: true registers cached tools/utilities with no spawn.
    std::fs::write(&config_path, config_for(&python, &trace, true)).unwrap();
    let lazy = session_tools(profile.path(), &McpSelection::Configured(None)).await;
    assert!(lazy.problems.is_empty(), "{:?}", lazy.problems);
    assert_eq!(
        initializations(&trace),
        1,
        "lazy registration must not spawn"
    );
    for name in [
        "mcp__lazy__echo",
        "mcp__lazy__list_resources",
        "mcp__lazy__read_resource",
        "mcp__lazy__list_prompts",
        "mcp__lazy__get_prompt",
    ] {
        let tool = tool(&lazy.tools, name);
        assert!(tool.lazy_server().is_some(), "{name} should be lazy");
        assert!(tool.client().is_none(), "{name} has no live client yet");
    }
    assert!(tool(&lazy.tools, "mcp__lazy__list_resources").is_utility());
    assert!(!tool(&lazy.tools, "mcp__lazy__echo").is_utility());

    // First real call connects on demand; the second call reuses the live client.
    let echo = tool(&lazy.tools, "mcp__lazy__echo");
    let first = echo.call_for_model(&json!({"text": "hi"})).await;
    let value: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(value["result"], json!("echo:hi"), "{first}");
    assert_eq!(initializations(&trace), 2);
    let second = echo.call_for_model(&json!({"text": "again"})).await;
    let value: Value = serde_json::from_str(&second).unwrap();
    assert_eq!(value["result"], json!("echo:again"));
    assert_eq!(initializations(&trace), 2);

    // Cached utility tools also trigger the deferred connect and dispatch live.
    shutdown_sessions();
    let lazy_again = session_tools(profile.path(), &McpSelection::Configured(None)).await;
    assert_eq!(
        initializations(&trace),
        2,
        "shutdown clears the lazy client"
    );
    let list = tool(&lazy_again.tools, "mcp__lazy__list_resources");
    assert!(list.client().is_none());
    let resources = list.call_for_model(&json!({})).await;
    let value: Value = serde_json::from_str(&resources).unwrap();
    assert_eq!(value["resources"][0]["uri"], json!("files://readme"));
    assert_eq!(initializations(&trace), 3);

    // Stale fingerprint falls back to eager discovery even with `lazy: true`.
    let fingerprint_profile = tempfile::tempdir().unwrap();
    let f_trace = fingerprint_profile.path().join("trace.jsonl");
    let f_config = fingerprint_profile.path().join("config.yaml");
    std::fs::write(&f_config, config_for(&python, &f_trace, true)).unwrap();
    std::fs::create_dir_all(
        cache_path(Some(fingerprint_profile.path()))
            .parent()
            .unwrap(),
    )
    .unwrap();
    std::fs::write(
        cache_path(Some(fingerprint_profile.path())),
        format!(
            "{{\"lazy\":{{\"fingerprint\":\"stale\",\"tools\":[{{\"name\":\"ghost\",\"description\":\"ghost\",\"inputSchema\":{{\"type\":\"object\"}}}}]}}}}"
        ),
    )
    .unwrap();
    let fallback = session_tools(fingerprint_profile.path(), &McpSelection::Configured(None)).await;
    assert!(fallback.problems.is_empty(), "{:?}", fallback.problems);
    assert_eq!(
        initializations(&f_trace),
        1,
        "stale cache must eagerly connect"
    );
    assert!(
        fallback
            .tools
            .iter()
            .all(|tool| tool.lazy_server().is_none())
    );
    shutdown_sessions();

    // Corrupt cache file is tolerated and falls back to eager discovery.
    let corrupt_profile = tempfile::tempdir().unwrap();
    let c_trace = corrupt_profile.path().join("trace.jsonl");
    let c_config = corrupt_profile.path().join("config.yaml");
    std::fs::write(&c_config, config_for(&python, &c_trace, true)).unwrap();
    std::fs::create_dir_all(cache_path(Some(corrupt_profile.path())).parent().unwrap()).unwrap();
    std::fs::write(cache_path(Some(corrupt_profile.path())), "{not json").unwrap();
    let fallback = session_tools(corrupt_profile.path(), &McpSelection::Configured(None)).await;
    assert!(fallback.problems.is_empty(), "{:?}", fallback.problems);
    assert_eq!(initializations(&c_trace), 1);
    assert!(
        fallback
            .tools
            .iter()
            .all(|tool| tool.lazy_server().is_none())
    );
    shutdown_sessions();
}
