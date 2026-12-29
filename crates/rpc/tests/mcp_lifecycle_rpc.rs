#![forbid(unsafe_code)]

//! Per-profile MCP lifecycle RPCs: add (explicit/preset), set_api_key, test (tools +
//! resources/prompts probe), status (cached runtime state) and remove.

use std::path::{Path, PathBuf};

use hermes_rpc::RpcServer;
use serde_json::{Value, json};

async fn request(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    server
        .dispatch(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .expect("rpc response")
}

async fn result(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    assert!(
        response.get("error").is_none(),
        "{method} failed: {response}"
    );
    response["result"].clone()
}

async fn error(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let response = request(server, id, method, params).await;
    response
        .get("error")
        .cloned()
        .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {response}"))
}

fn python() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn fake_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py")
}

fn read_config(root: &Path) -> Value {
    let text = std::fs::read_to_string(root.join("config.yaml")).unwrap_or_default();
    hermes_config::document::parse_document(&text).unwrap_or(Value::Null)
}

#[tokio::test]
async fn mcp_servers_add_set_key_test_status_remove() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("config.yaml"), "model:\n  default: safe-model\n").unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut id = 0;
    let mut next = || {
        id += 1;
        id
    };

    // Empty status is valid and never connects.
    let status = result(&server, next(), "mcp.servers.status", json!({})).await;
    assert_eq!(status["servers"], json!([]));
    assert!(status["checked_at"].as_u64().unwrap() > 0);

    // Add explicit HTTP config.
    let added = result(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "weather", "config": {"url": "https://mcp.example.test/weather"}}),
    )
    .await;
    assert_eq!(added["ok"], true);
    assert_eq!(added["server"]["transport"], "http");
    assert_eq!(added["server"]["url"], "https://mcp.example.test/weather");
    assert_eq!(added["server"]["source"], "config");
    assert_eq!(added["server"]["plugin"], Value::Null);
    let stored = read_config(&root);
    assert_eq!(
        hermes_config::document::get_path(&stored, "mcp_servers.weather.url").unwrap(),
        Some(&json!("https://mcp.example.test/weather"))
    );

    // Duplicate / invalid transport / unknown preset errors use upstream codes.
    let duplicate = error(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "weather", "config": {"url": "https://mcp.example.test/weather"}}),
    )
    .await;
    assert_eq!(duplicate["code"], 4090);
    let empty = error(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "empty", "config": {}}),
    )
    .await;
    assert_eq!(empty["code"], 4063);
    let unknown = error(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "unknown", "preset": "no-such-preset"}),
    )
    .await;
    assert_eq!(unknown["code"], 4063);
    let missing_name = error(
        &server,
        next(),
        "mcp.servers.add",
        json!({"config": {"url": "https://mcp.example.test/mcp"}}),
    )
    .await;
    assert_eq!(missing_name["code"], 4063);

    // Built-in preset application.
    let preset = result(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "codex", "preset": "codex"}),
    )
    .await;
    assert_eq!(preset["ok"], true);
    assert_eq!(preset["server"]["command"], "codex");
    assert_eq!(preset["server"]["args"], json!(["mcp-server"]));

    // API key secrets land in .env; config only keeps ${ENV} references.
    let keyed = result(
        &server,
        next(),
        "mcp.servers.set_api_key",
        json!({"name": "weather", "value": "Bearer sk-secret-123"}),
    )
    .await;
    assert_eq!(keyed["ok"], true);
    assert_eq!(keyed["env_var"], "MCP_WEATHER_API_KEY");
    let stored = read_config(&root);
    assert_eq!(
        hermes_config::document::get_path(&stored, "mcp_servers.weather.headers.Authorization")
            .unwrap(),
        Some(&json!("Bearer ${MCP_WEATHER_API_KEY}"))
    );
    let config_text = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(!config_text.contains("sk-secret-123"), "{config_text}");
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap();
    assert!(
        env_text.contains("MCP_WEATHER_API_KEY=sk-secret-123"),
        "{env_text}"
    );

    // stdio API key references an env block entry.
    result(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "localtool", "config": {"command": "localtool-bin"}}),
    )
    .await;
    let local = result(
        &server,
        next(),
        "mcp.servers.set_api_key",
        json!({"name": "localtool", "env_var": "LOCALTOOL_TOKEN", "value": "tok-xyz"}),
    )
    .await;
    assert_eq!(local["env_var"], "LOCALTOOL_TOKEN");
    let stored = read_config(&root);
    assert_eq!(
        hermes_config::document::get_path(&stored, "mcp_servers.localtool.env.LOCALTOOL_TOKEN")
            .unwrap(),
        Some(&json!("${LOCALTOOL_TOKEN}"))
    );
    let invalid_key = error(
        &server,
        next(),
        "mcp.servers.set_api_key",
        json!({"name": "weather", "value": "Bearer"}),
    )
    .await;
    assert_eq!(invalid_key["code"], 4063);
    let missing_key_server = error(
        &server,
        next(),
        "mcp.servers.set_api_key",
        json!({"name": "ghost", "value": "x"}),
    )
    .await;
    assert_eq!(missing_key_server["code"], 4064);
    let missing_value = error(
        &server,
        next(),
        "mcp.servers.set_api_key",
        json!({"name": "weather"}),
    )
    .await;
    assert_eq!(missing_value["code"], 4063);

    // Disabled server + status projection (no error text / secret fields).
    result(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "off", "config": {"command": "off-bin", "enabled": false}}),
    )
    .await;
    let status = result(&server, next(), "mcp.servers.status", json!({})).await;
    let rows = status["servers"].as_array().unwrap();
    let names: Vec<&str> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["codex", "localtool", "off", "weather"], "{rows:?}");
    let weather = rows.iter().find(|row| row["name"] == "weather").unwrap();
    assert_eq!(weather["status"], "configured");
    assert_eq!(weather["tools"], 0);
    assert_eq!(weather["connected"], false);
    assert_eq!(weather["disabled"], false);
    assert_eq!(weather["needs_auth"], false);
    assert!(weather.get("error").is_none());
    let off = rows.iter().find(|row| row["name"] == "off").unwrap();
    assert_eq!(off["status"], "disabled");
    assert_eq!(off["disabled"], true);
    assert_eq!(off["needs_auth"], false);

    // Live probe returns tools + resources/prompts counts.
    let Some(python) = python() else { return };
    let script = fake_script().display().to_string();
    result(
        &server,
        next(),
        "mcp.servers.add",
        json!({
            "name": "fake",
            "config": {
                "command": python.display().to_string(),
                "args": [script],
                "env": {"FAKE_MCP_MODE": "full"}
            }
        }),
    )
    .await;
    let tested = result(&server, next(), "mcp.servers.test", json!({"name": "fake"})).await;
    assert_eq!(tested["ok"], true, "{tested}");
    let tool_names: Vec<&str> = tested["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tool_names.contains(&"echo"), "{tool_names:?}");
    assert_eq!(tested["prompts"], 2);
    assert_eq!(tested["resources"], 2);
    assert_eq!(tested["oauth_needed"], false);
    assert_eq!(tested["oauth_tokens_present"], Value::Null);

    // Probe failure is a normal ok:false result, not an RPC error.
    result(
        &server,
        next(),
        "mcp.servers.add",
        json!({"name": "broken", "config": {"command": "hermes-no-such-mcp-binary"}}),
    )
    .await;
    let failed = result(
        &server,
        next(),
        "mcp.servers.test",
        json!({"name": "broken"}),
    )
    .await;
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["tools"], json!([]));
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{failed}"
    );
    let missing_test = error(
        &server,
        next(),
        "mcp.servers.test",
        json!({"name": "ghost"}),
    )
    .await;
    assert_eq!(missing_test["code"], 4064);

    // Remove + not found + unknown params validation.
    let removed = result(
        &server,
        next(),
        "mcp.servers.remove",
        json!({"name": "weather"}),
    )
    .await;
    assert_eq!(removed["ok"], true);
    assert_eq!(removed["removed"], true);
    let removed_again = error(
        &server,
        next(),
        "mcp.servers.remove",
        json!({"name": "weather"}),
    )
    .await;
    assert_eq!(removed_again["code"], 4064);
    let bogus = error(
        &server,
        next(),
        "mcp.servers.test",
        json!({"name": "fake", "bogus": true}),
    )
    .await;
    assert_eq!(bogus["code"], 4000);

    // List summaries redact URLs and expose args/env key names (never values).
    let listed = result(&server, next(), "mcp.servers.list", json!({})).await;
    let codex = listed["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "codex")
        .unwrap();
    assert_eq!(codex["args"], json!(["mcp-server"]));
    assert_eq!(codex["source"], "config");
    assert_eq!(codex["plugin"], Value::Null);
}
