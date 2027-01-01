#![forbid(unsafe_code)]

//! Generated resource-subscription utilities: opt-in config + explicit `resources.subscribe`
//! capability gating, client-side tracking, schema-cache rows and fake-server dispatch.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_tools::mcp::cache::utility_rows_for_config;
use hermes_tools::mcp::registry::connection_tools;
use hermes_tools::mcp::{InitializeResult, McpToolSet, ServerConfig, UtilityKind, parse_servers};
use serde_json::{Value, json};

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
            .map(|path| path.display().to_string())
    })
}

fn fake_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py")
}

fn config_for(python: &str, home: &Path, mode: &str) -> ServerConfig {
    let mut config = ServerConfig::for_command(python);
    config.args = vec![fake_script().display().to_string()];
    config
        .env
        .insert("FAKE_MCP_MODE".to_owned(), mode.to_owned());
    config.hermes_home = Some(home.to_path_buf());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    config.lifecycle.max_initial_connect_retries = 0;
    config
}

fn initialize(capabilities: Value) -> InitializeResult {
    InitializeResult {
        protocol_version: "2025-03-26".to_owned(),
        capabilities: Some(capabilities),
        server_info: None,
    }
}

#[test]
fn subscription_utilities_require_opt_in_and_explicit_subscribe_capability() {
    let mut config = ServerConfig::for_command("fake");
    config.resource_subscriptions = true;
    let reserved = BTreeSet::new();
    let with_subscribe = initialize(json!({
        "tools": {},
        "resources": {"listChanged": true, "subscribe": true},
        "prompts": {}
    }));
    let (tools, kinds) = connection_tools("srv", &config, &with_subscribe, &[], &reserved);
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool.registry_name.as_str())
        .collect();
    assert!(names.contains(&"mcp__srv__subscribe_resource"), "{names:?}");
    assert!(
        names.contains(&"mcp__srv__unsubscribe_resource"),
        "{names:?}"
    );
    assert_eq!(
        kinds.get("mcp__srv__subscribe_resource"),
        Some(&UtilityKind::SubscribeResource)
    );
    assert_eq!(
        kinds.get("mcp__srv__unsubscribe_resource"),
        Some(&UtilityKind::UnsubscribeResource)
    );
    let rows = utility_rows_for_config("srv", &config, with_subscribe.capabilities.as_ref());
    let keys: Vec<&str> = rows
        .iter()
        .filter_map(|row| row["handler_key"].as_str())
        .collect();
    assert!(keys.contains(&"subscribe_resource"), "{keys:?}");
    assert!(keys.contains(&"unsubscribe_resource"), "{keys:?}");

    // Missing subscribe capability (spec default false) keeps the older resource tools only.
    let without_subscribe = initialize(json!({"resources": {"listChanged": true}}));
    let (tools, _) = connection_tools("srv", &config, &without_subscribe, &[], &reserved);
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool.registry_name.as_str())
        .collect();
    assert!(names.contains(&"mcp__srv__list_resources"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.contains("subscribe_resource")),
        "{names:?}"
    );
    let rows = utility_rows_for_config("srv", &config, without_subscribe.capabilities.as_ref());
    assert!(
        rows.iter()
            .all(|row| row["handler_key"] != json!("subscribe_resource"))
    );

    // Opt-in off keeps them absent even when the server advertises subscribe.
    config.resource_subscriptions = false;
    let (tools, _) = connection_tools("srv", &config, &with_subscribe, &[], &reserved);
    assert!(tools.iter().all(|tool| {
        !tool.registry_name.ends_with("subscribe_resource")
            && !tool.registry_name.ends_with("unsubscribe_resource")
    }));
    let rows = utility_rows_for_config("srv", &config, with_subscribe.capabilities.as_ref());
    assert!(
        rows.iter()
            .all(|row| row["handler_key"] != json!("subscribe_resource"))
    );

    // Config manifest parsing accepts the additive flag and defaults it off.
    let parsed = parse_servers(
        "mcp_servers:\n  opted_in:\n    command: fake\n    resource_subscriptions: true\n  defaulted:\n    command: fake\n",
    );
    assert!(parsed["opted_in"].resource_subscriptions);
    assert!(!parsed["defaulted"].resource_subscriptions);
}

#[tokio::test]
async fn generated_subscription_tools_dispatch_track_and_validate_uri() {
    let Some(python) = python() else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let trace = home.path().join("trace.jsonl");
    let mut config = config_for(&python, home.path(), "full");
    config
        .env
        .insert("FAKE_MCP_TRACE".to_owned(), trace.display().to_string());
    config.resource_subscriptions = true;
    let mut toolset = McpToolSet::new();
    let names = toolset.connect("full", &config).await.unwrap();
    for expected in [
        "mcp__full__subscribe_resource",
        "mcp__full__unsubscribe_resource",
    ] {
        assert!(names.contains(&expected.to_owned()), "{names:?}");
        assert!(toolset.tool(expected).unwrap().is_utility());
    }

    let subscribed = toolset
        .call(
            "mcp__full__subscribe_resource",
            &json!({"uri": "blob://data.bin"}),
        )
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&subscribed).unwrap();
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["subscribed"], json!(true));
    assert_eq!(value["active"], json!(["blob://data.bin"]));

    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        entries.iter().any(|message| {
            message["method"] == json!("resources/subscribe")
                && message["params"]["uri"] == json!("blob://data.bin")
        }),
        "{entries:?}"
    );

    let missing = toolset
        .call("mcp__full__subscribe_resource", &json!({}))
        .await
        .unwrap();
    assert!(
        serde_json::from_str::<Value>(&missing).unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("Missing required parameter 'uri'")
    );

    let unsubscribed = toolset
        .call(
            "mcp__full__unsubscribe_resource",
            &json!({"uri": "blob://data.bin"}),
        )
        .await
        .unwrap();
    let value: Value = serde_json::from_str(&unsubscribed).unwrap();
    assert_eq!(value["ok"], json!(true));
    assert_eq!(value["subscribed"], json!(false));
    assert_eq!(value["active"], json!([]));
    let entries: Vec<Value> = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        entries.iter().any(|message| {
            message["method"] == json!("resources/unsubscribe")
                && message["params"]["uri"] == json!("blob://data.bin")
        }),
        "{entries:?}"
    );

    // Opt-in off: tools are absent and direct utility dispatch still works on the raw client.
    let mut off = config.clone();
    off.resource_subscriptions = false;
    let mut disabled = McpToolSet::new();
    let names = disabled.connect("off", &off).await.unwrap();
    assert!(
        names
            .iter()
            .all(|name| !name.ends_with("subscribe_resource")
                && !name.ends_with("unsubscribe_resource")),
        "{names:?}"
    );
}
