#![forbid(unsafe_code)]

//! Dashboard memory-provider status/config/reset routes over a live gateway loopback server.

use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;

const TOKEN: &str = "dashboard-session-token-32-characters";
const KEY: &str = "synthetic-gateway-key-32-characters";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(profile.join("memories")).unwrap();
    std::fs::write(profile.join("memories/MEMORY.md"), "fact").unwrap();
    std::fs::write(profile.join("memories/USER.md"), "user").unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: profile-model\n  base_url: http://127.0.0.1:1/v1/\nmemory:\n  provider: \"\"\n  fake:\n    workspace: pre\n",
    )
    .unwrap();
    std::fs::write(profile.join(".env"), "FAKE_API_KEY=initial-secret\n").unwrap();
    let plugin = profile.join("plugins/fake");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("config_schema.json"),
        r#"{
          "name": "fake",
          "label": "Fake Provider",
          "fields": [
            {"key": "workspace", "label": "Workspace", "kind": "text", "required": true},
            {"key": "mode", "label": "Mode", "kind": "select", "default": "one",
             "options": [{"value": "one", "label": "One"}, {"value": "two", "label": "Two"}]},
            {"key": "saveMessages", "label": "Save messages", "kind": "bool", "default": "true"},
            {"key": "apiKey", "label": "API key", "kind": "secret", "env_key": "FAKE_API_KEY"}
          ]
        }"#,
    )
    .unwrap();
    profile
}

fn start_gateway(state: &Path) -> (ChildGuard, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env("HERMES_DASHBOARD_SESSION_TOKEN", TOKEN)
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder", "gateway"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout.take(512))
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (child, base)
}

#[tokio::test]
async fn memory_status_provider_config_and_reset_routes() {
    let state = tempdir().unwrap();
    let profile = seed(state.path());
    let (_child, base) = start_gateway(state.path());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();

    // Protected route fails closed without credentials.
    let response = client
        .get(format!("{base}/api/memory"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);

    let status: Value = client
        .get(format!("{base}/api/memory"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["active"], json!(""));
    assert_eq!(status["builtin_files"]["memory"], json!(4));
    assert_eq!(status["builtin_files"]["user"], json!(4));
    let fake = status["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "fake")
        .expect("fake provider row");
    assert_eq!(fake["status"], json!("ready"));
    assert_eq!(fake["configured"], json!(true));
    assert_eq!(fake["missing"], json!(false));

    // Select the ready provider.
    let selected: Value = client
        .put(format!("{base}/api/memory/provider"))
        .bearer_auth(TOKEN)
        .json(&json!({"provider": "fake"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected["ok"], json!(true));
    assert_eq!(selected["active"], json!("fake"));
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("provider: fake")
    );

    // Declared config GET keeps secrets write-only and reports presence.
    let config: Value = client
        .get(format!(
            "{base}/api/memory/providers/fake/config?surface=declared"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["name"], json!("fake"));
    let fields = config["fields"].as_array().unwrap();
    let by_key = |key: &str| {
        fields
            .iter()
            .find(|field| field["key"] == key)
            .unwrap_or_else(|| panic!("missing field {key}"))
    };
    assert_eq!(by_key("workspace")["value"], json!("pre"));
    assert_eq!(by_key("mode")["value"], json!("one"));
    assert_eq!(by_key("saveMessages")["value"], json!("true"));
    assert_eq!(by_key("apiKey")["value"], json!(""));
    assert_eq!(by_key("apiKey")["is_set"], json!(true));
    assert!(!config.to_string().contains("initial-secret"));

    // PUT writes non-secret fields to the provider flat JSON and secrets to .env.
    let response = client
        .put(format!(
            "{base}/api/memory/providers/fake/config?surface=declared"
        ))
        .bearer_auth(TOKEN)
        .json(&json!({"values": {
            "workspace": "myws",
            "mode": "two",
            "saveMessages": "false",
            "apiKey": "new-secret"
        }}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("fake/config.json")).unwrap())
            .unwrap();
    assert_eq!(stored["workspace"], json!("myws"));
    assert_eq!(stored["mode"], json!("two"));
    assert_eq!(stored["saveMessages"], json!(false));
    assert!(stored.get("apiKey").is_none());
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(env.contains("FAKE_API_KEY=new-secret"), "{env}");
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("provider: fake")
    );

    let config: Value = client
        .get(format!(
            "{base}/api/memory/providers/fake/config?surface=declared"
        ))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!config.to_string().contains("new-secret"));
    let fields = config["fields"].as_array().unwrap();
    let by_key = |key: &str| {
        fields
            .iter()
            .find(|field| field["key"] == key)
            .unwrap_or_else(|| panic!("missing field {key}"))
    };
    assert_eq!(by_key("workspace")["value"], json!("myws"));
    assert_eq!(by_key("mode")["value"], json!("two"));
    assert_eq!(by_key("saveMessages")["value"], json!("false"));
    assert_eq!(by_key("saveMessages")["is_set"], json!(true));
    assert_eq!(by_key("apiKey")["is_set"], json!(true));

    // Invalid values fail with 400 before saving a secret or changing stored config.
    let response = client
        .put(format!(
            "{base}/api/memory/providers/fake/config?surface=declared"
        ))
        .bearer_auth(TOKEN)
        .json(&json!({"values": {"mode": "bogus", "apiKey": "should-not-save"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("Invalid value for 'mode'")
    );
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(env.contains("FAKE_API_KEY=new-secret"), "{env}");
    assert!(!env.contains("should-not-save"), "{env}");
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("fake/config.json")).unwrap())
            .unwrap();
    assert_eq!(stored["mode"], json!("two"));

    // Reset deletes only the requested built-in store.
    let reset: Value = client
        .post(format!("{base}/api/memory/reset"))
        .bearer_auth(TOKEN)
        .json(&json!({"target": "user"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reset["ok"], json!(true));
    assert_eq!(reset["deleted"], json!(["USER.md"]));
    assert!(!profile.join("memories/USER.md").exists());
    assert!(profile.join("memories/MEMORY.md").exists());

    // Selecting a core sentinel returns to the built-in store.
    let selected: Value = client
        .put(format!("{base}/api/memory/provider"))
        .bearer_auth(TOKEN)
        .json(&json!({"provider": "builtin"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected["active"], json!(""));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: \"\""), "{config}");
}
