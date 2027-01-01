#![forbid(unsafe_code)]

//! `manage_connections` MCP card/backend wiring: catalog install forwards the card's `env` map to
//! the injected runtime, skipped rows skip it, no-card initiated outcomes surface the
//! authorization URL with the no-card note, and enable/authorize outcomes carry discovered tools
//! and `discovery_error` rows.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_tools::connections::ConnectionsTool;
use hermes_tools::desktop_ui::DesktopBackend;
use hermes_tools::mcp::connector::{ConnectorOutcome, McpConnectorRuntime};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct FakeDesktop {
    replies: Arc<Mutex<VecDeque<Option<Value>>>>,
}

impl FakeDesktop {
    fn push(&self, reply: Option<Value>) {
        self.replies.lock().unwrap().push_back(reply);
    }
}

impl DesktopBackend for FakeDesktop {
    fn available(&self) -> bool {
        true
    }

    fn connection_card(&self, _payload: Value) -> Result<Option<Value>, String> {
        Ok(self.replies.lock().unwrap().pop_front().flatten())
    }
}

#[derive(Clone, Default)]
struct FakeConnector {
    calls: Arc<Mutex<Vec<String>>>,
    install_env: Arc<Mutex<BTreeMap<String, String>>>,
}

impl McpConnectorRuntime for FakeConnector {
    fn install(
        &self,
        _profile: &Path,
        name: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<ConnectorOutcome, String> {
        self.calls.lock().unwrap().push(format!("install:{name}"));
        *self.install_env.lock().unwrap() = env.clone();
        Ok(ConnectorOutcome::connected(
            "installed",
            vec![json!({"name": "echo", "description": "Echo"})],
        ))
    }

    fn enable(&self, _profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
        self.calls.lock().unwrap().push(format!("enable:{name}"));
        Ok(ConnectorOutcome::Connected {
            detail: "enabled".to_owned(),
            tools: vec![json!({"name": "search", "description": "Search"})],
            discovery_error: Some("discovery later".to_owned()),
        })
    }

    fn authorize(&self, _profile: &Path, name: &str) -> Result<ConnectorOutcome, String> {
        self.calls.lock().unwrap().push(format!("authorize:{name}"));
        Ok(ConnectorOutcome::Initiated {
            connect_url: "https://auth.example.test/authorize?state=s".to_owned(),
            detail: Some("Open the URL".to_owned()),
        })
    }
}

fn write_catalog(root: &Path) {
    let demo = root.join("demo");
    std::fs::create_dir_all(&demo).unwrap();
    std::fs::write(
        demo.join("manifest.yaml"),
        r#"manifest_version: 1
name: demo
description: Demo MCP
transport:
  type: http
  url: https://mcp.example.test/mcp
auth:
  type: api_key
  env:
    - name: DEMO_LABEL
      prompt: Label
      required: true
      secret: false
    - name: DEMO_TOKEN
      prompt: Token
      required: true
      secret: true
    - name: MCP_DEMO_API_KEY
      prompt: API key
      required: true
      secret: true
tools:
  default_enabled: ["echo"]
"#,
    )
    .unwrap();
}

#[test]
fn manage_connections_mcp_card_forwards_env_and_preserves_outcomes() {
    let catalog = tempfile::tempdir().unwrap();
    write_catalog(catalog.path());

    let profile_dir = tempfile::tempdir().unwrap();
    let profile = profile_dir.path();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\nmcp_servers:\n  paper:\n    command: paper-mcp\n    enabled: false\n    disabled: true\n",
    )
    .unwrap();

    let connector = Arc::new(FakeConnector::default());
    let card = FakeDesktop::default();
    // 1) install approved with the card's env map
    card.push(Some(json!({"targets": [{
        "name": "demo",
        "status": "approved",
        "env": {"DEMO_LABEL": "label", "DEMO_TOKEN": "secret-token"}
    }]})));
    // 2) enable approved
    card.push(Some(
        json!({"targets": [{"name": "paper", "status": "approved"}]}),
    ));
    // 3) authorize skipped (runtime must not be called)
    card.push(Some(
        json!({"targets": [{"name": "paper", "status": "skipped"}]}),
    ));
    let tool = ConnectionsTool::new(profile)
        .with_mcp_connector(connector.clone())
        .with_backend(Arc::new(card))
        .with_catalog_root(catalog.path());

    let installed: Value = serde_json::from_str(&tool.invoke(&json!({
        "action": "install",
        "connectors": [{"name": "demo", "mcp": true}]
    })))
    .unwrap();
    assert_eq!(installed["targets"][0]["state"], "connected", "{installed}");
    assert_eq!(installed["targets"][0]["detail"], "installed");
    assert_eq!(
        installed["targets"][0]["tools"],
        json!([{"name": "echo", "description": "Echo"}])
    );
    assert_eq!(installed["status"], "settled");
    let env = connector.install_env.lock().unwrap().clone();
    assert_eq!(env["DEMO_LABEL"], "label");
    assert_eq!(env["DEMO_TOKEN"], "secret-token");
    assert!(!installed.to_string().contains("secret-token"));

    let enabled: Value = serde_json::from_str(&tool.invoke(&json!({
        "action": "enable",
        "connectors": [{"name": "paper", "mcp": true}]
    })))
    .unwrap();
    assert_eq!(enabled["targets"][0]["state"], "connected");
    assert_eq!(enabled["targets"][0]["detail"], "enabled");
    assert_eq!(
        enabled["targets"][0]["tools"],
        json!([{"name": "search", "description": "Search"}])
    );
    assert_eq!(enabled["targets"][0]["discovery_error"], "discovery later");

    let skipped: Value = serde_json::from_str(&tool.invoke(&json!({
        "action": "authorize",
        "connectors": [{"name": "paper", "mcp": true}]
    })))
    .unwrap();
    assert_eq!(skipped["targets"][0]["state"], "skipped");
    assert_eq!(
        *connector.calls.lock().unwrap(),
        vec!["install:demo".to_owned(), "enable:paper".to_owned()]
    );

    // No card: an OAuth-start outcome is initiated with the authorization URL and no-card note.
    let initiated_connector = Arc::new(FakeConnector::default());
    let no_card = ConnectionsTool::new(profile)
        .with_mcp_connector(initiated_connector.clone())
        .with_catalog_root(catalog.path());
    let initiated: Value = serde_json::from_str(&no_card.invoke(&json!({
        "action": "authorize",
        "connectors": [{"name": "paper", "mcp": true}]
    })))
    .unwrap();
    assert_eq!(initiated["status"], "initiated", "{initiated}");
    assert_eq!(initiated["settled_by"], "continue");
    assert_eq!(initiated["targets"][0]["state"], "initiated");
    assert_eq!(
        initiated["targets"][0]["connect_url"],
        "https://auth.example.test/authorize?state=s"
    );
    assert_eq!(initiated["targets"][0]["detail"], "Open the URL");
    assert!(
        initiated["note"]
            .as_str()
            .unwrap()
            .contains("Show any connect_url")
    );

    // No card install failure surfaces the runtime's sanitized detail.
    let failing = Arc::new(FakeConnector::default());
    let failing_tool = ConnectionsTool::new(profile)
        .with_mcp_connector(failing)
        .with_catalog_root(catalog.path());
    let failed: Value = serde_json::from_str(&failing_tool.invoke(&json!({
        "action": "authorize",
        "connectors": [{"name": "ghost", "mcp": true}]
    })))
    .unwrap();
    assert!(
        failed["error"]
            .as_str()
            .is_some_and(|text| text.contains("unknown MCP server(s) for authorize")),
        "{failed}"
    );
}
