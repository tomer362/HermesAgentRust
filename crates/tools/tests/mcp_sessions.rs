#![forbid(unsafe_code)]

//! Lifecycle of the per-profile connections shared by session turns.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hermes_tools::mcp::{McpSelection, SessionTools, session_tools};
use serde_json::{Value, json};

fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn server(python: &Path, trace: &Path, mode: &str) -> String {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py");
    format!(
        "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_TRACE: {}\n      FAKE_MCP_MODE: {}\n",
        json!(python),
        json!(script),
        json!(trace),
        json!(mode)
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

async fn all(profile: &Path) -> SessionTools {
    session_tools(profile, &McpSelection::Configured(None)).await
}

#[tokio::test]
async fn session_connections_advertise_and_can_disable_interactive_capabilities() {
    let Some(python) = python() else { return };
    let profile = tempfile::tempdir().unwrap();
    let trace = profile.path().join("caps-trace.jsonl");
    let config_path = profile.path().join("config.yaml");
    let config = server(&python, &trace, "interactive");
    std::fs::write(&config_path, &config).unwrap();
    let first = all(profile.path()).await;
    assert!(!first.tools.is_empty(), "{:?}", first.problems);
    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let initializes: Vec<&Value> = entries
        .iter()
        .filter(|message| message["method"] == "initialize")
        .collect();
    assert_eq!(initializes.len(), 1);
    let caps = &initializes[0]["params"]["capabilities"];
    assert_eq!(caps["sampling"], json!({}));
    assert_eq!(caps["elicitation"], json!({}));

    let disabled =
        config + "    sampling:\n      enabled: false\n    elicitation:\n      enabled: false\n";
    std::fs::write(&config_path, disabled).unwrap();
    let second = all(profile.path()).await;
    assert!(!second.tools.is_empty(), "{:?}", second.problems);
    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect();
    let initializes: Vec<&Value> = entries
        .iter()
        .filter(|message| message["method"] == "initialize")
        .collect();
    assert_eq!(initializes.len(), 2);
    let caps = &initializes[1]["params"]["capabilities"];
    assert!(caps.get("sampling").is_none(), "{caps}");
    assert!(caps.get("elicitation").is_none(), "{caps}");
}

#[tokio::test]
async fn connections_are_reused_until_the_configuration_changes() {
    let Some(python) = python() else { return };
    let profile = tempfile::tempdir().unwrap();
    let trace = profile.path().join("trace.jsonl");
    let config = profile.path().join("config.yaml");
    std::fs::write(&config, server(&python, &trace, "")).unwrap();

    let first = all(profile.path()).await;
    assert!(first.problems.is_empty(), "{:?}", first.problems);
    assert!(first.tools.iter().any(|tool| tool.raw_name() == "echo"));
    assert_eq!(all(profile.path()).await.tools.len(), first.tools.len());
    assert_eq!(initializations(&trace), 1);

    std::fs::write(&config, server(&python, &trace, "full")).unwrap();
    assert!(!all(profile.path()).await.tools.is_empty());
    assert_eq!(initializations(&trace), 2);

    // The global suppression list wins over the default selection.
    let disabled = server(&python, &trace, "full") + "agent:\n  disabled_toolsets: [mcp-fake]\n";
    std::fs::write(&config, disabled).unwrap();
    assert!(all(profile.path()).await.tools.is_empty());

    std::fs::write(&config, "model: {}\n").unwrap();
    assert!(all(profile.path()).await.tools.is_empty());
    assert_eq!(initializations(&trace), 2);
}

#[tokio::test]
async fn a_hanging_server_costs_one_bounded_wait_and_one_warning() {
    let Some(python) = python() else { return };
    let profile = tempfile::tempdir().unwrap();
    let trace = profile.path().join("trace.jsonl");
    let config = server(&python, &trace, "hang_init")
        + "mcp_single_query_discovery_timeout: 1.0\nmcp_discovery_timeout: 0.1\n";
    std::fs::write(profile.path().join("config.yaml"), config).unwrap();

    let started = Instant::now();
    let first = all(profile.path()).await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(first.tools.is_empty());
    assert_eq!(first.problems.len(), 1);
    assert!(first.problems[0].contains("still connecting"));

    let started = Instant::now();
    let second = all(profile.path()).await;
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(second.problems.is_empty(), "{:?}", second.problems);
}
