//! Loopback dashboard tests for memory-provider runtime depth: setup dependency runner, OAuth
//! seams, `storage=provider` writers, legacy `get_config_schema()` panels, dynamic schema options
//! and profile lifecycle hooks.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use hermes_config::memory_provider::{
    KIND_BOOL, KIND_NUMBER, KIND_SECRET, KIND_SELECT, KIND_TEXT, ProviderField, ProviderFieldOption,
};
use hermes_tools::memory_provider::{MemoryProvider, MemoryProviderRegistry, ProviderConfigValues};
use serde_json::{Map, Value, json};

use super::memory_runtime::{MemoryOAuthFlowError, MemoryProviderOAuthFlow};
use super::tests::{ScriptedRunner, TOKEN, dashboard, spawn_gateway, test_root, test_state};
use hermes_config::memory_setup::{MemorySetupRunner, SetupCommandOutput, SetupCommandRequest};

fn admin_client() -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

fn field(
    key: &str,
    kind: &str,
    default: &str,
    env_key: Option<&str>,
    options: &[&str],
) -> ProviderField {
    ProviderField {
        key: key.to_owned(),
        label: String::new(),
        kind: kind.to_owned(),
        default: default.to_owned(),
        description: String::new(),
        placeholder: String::new(),
        options: options
            .iter()
            .map(|value| ProviderFieldOption {
                value: (*value).to_owned(),
                label: (*value).to_owned(),
                description: String::new(),
            })
            .collect(),
        env_key: env_key.map(str::to_owned),
        aliases: Vec::new(),
        env_fallbacks: Vec::new(),
        inline: false,
        group: String::new(),
        info: String::new(),
        scope: "host".to_owned(),
        required: false,
        url: String::new(),
    }
}

#[derive(Default)]
struct OwnState {
    fail_read: bool,
    fail_write: bool,
    writes: usize,
}

struct OwnProvider {
    name: String,
    state: Arc<Mutex<OwnState>>,
}

fn own_file(home: &Path, name: &str) -> PathBuf {
    home.join(format!("{name}.json"))
}

fn read_own_json(home: &Path, name: &str) -> Result<Map<String, Value>, String> {
    let path = own_file(home, name);
    let text = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(format!("{} is not a regular file", path.display()));
            }
            fs::read_to_string(&path)
                .map_err(|error| format!("read {}: {error}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("inspect {}: {error}", path.display())),
    };
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("parse {}: {error}", path.display()))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| format!("{} must contain a JSON object", path.display()))
}

impl MemoryProvider for OwnProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_available(&self) -> bool {
        true
    }

    fn read_config_fields(&self, hermes_home: &Path) -> Result<ProviderConfigValues, String> {
        if self.state.lock().unwrap().fail_read {
            return Err("provider read failed".to_owned());
        }
        let config = read_own_json(hermes_home, &self.name)?;
        let mut values = Map::new();
        if let Some(base_url) = config.get("baseUrl") {
            values.insert("baseUrl".to_owned(), base_url.clone());
        }
        if let Some(block) = config
            .get("hosts")
            .and_then(|hosts| hosts.get("hermes"))
            .and_then(Value::as_object)
        {
            values.extend(block.clone());
        }
        let placeholders = Map::from_iter([
            ("workspace".to_owned(), json!("hermes")),
            ("aiPeer".to_owned(), json!("hermes")),
        ]);
        Ok(ProviderConfigValues {
            values,
            placeholders,
        })
    }

    fn write_config_fields(&mut self, values: &Value, hermes_home: &Path) -> Result<(), String> {
        if self.state.lock().unwrap().fail_write {
            return Err("provider refused write".to_owned());
        }
        let mut config = read_own_json(hermes_home, &self.name)?;
        let object = values
            .as_object()
            .ok_or_else(|| "write values must be an object".to_owned())?;
        let mut base_url: Option<Option<Value>> = None;
        let mut block_updates: Vec<(String, Option<Value>)> = Vec::new();
        for (key, value) in object {
            if key == "baseUrl" {
                base_url = Some((!value.is_null()).then(|| value.clone()));
            } else {
                block_updates.push((key.clone(), (!value.is_null()).then(|| value.clone())));
            }
        }
        if let Some(change) = base_url {
            match change {
                Some(value) => {
                    config.insert("baseUrl".to_owned(), value);
                }
                None => {
                    config.remove("baseUrl");
                }
            }
        }
        let mut block = config
            .get("hosts")
            .and_then(|hosts| hosts.get("hermes"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, value) in block_updates {
            match value {
                Some(value) => {
                    block.insert(key, value);
                }
                None => {
                    block.remove(&key);
                }
            }
        }
        let hosts = config
            .entry("hosts".to_owned())
            .or_insert_with(|| json!({}));
        if !hosts.is_object() {
            *hosts = json!({});
        }
        hosts
            .as_object_mut()
            .expect("hosts object")
            .insert("hermes".to_owned(), Value::Object(block));
        fs::write(
            own_file(hermes_home, &self.name),
            serde_json::to_string(&Value::Object(config)).expect("json"),
        )
        .map_err(|error| format!("write provider config: {error}"))?;
        self.state.lock().unwrap().writes += 1;
        Ok(())
    }
}

struct NoWriterProvider {
    name: String,
}

impl MemoryProvider for NoWriterProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_available(&self) -> bool {
        true
    }
}

fn own_schema(name: &str, label: &str) -> String {
    json!({
        "name": name,
        "label": label,
        "storage": "provider",
        "fields": [
            {"key": "apiKey", "label": "API key", "kind": "secret", "env_key": format!("{}_API_KEY", name.to_ascii_uppercase())},
            {"key": "baseUrl", "label": "Base URL", "kind": "text"},
            {"key": "workspace", "label": "Workspace", "kind": "text"},
            {"key": "saveMessages", "label": "Save messages", "kind": "bool", "default": "true"}
        ]
    })
    .to_string()
}

fn seed_plugin(root: &Path, name: &str, schema: Option<String>, manifest: Option<&str>) {
    let plugin = root.join("plugins").join(name);
    fs::create_dir_all(&plugin).unwrap();
    let has_schema = schema.is_some();
    if let Some(schema) = schema {
        fs::write(plugin.join("config_schema.json"), schema).unwrap();
    }
    if let Some(manifest) = manifest {
        fs::write(plugin.join("plugin.yaml"), manifest).unwrap();
    } else if !has_schema {
        fs::write(
            plugin.join("plugin.yaml"),
            format!("name: {name}\nkind: memory\n"),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn storage_provider_writer_reads_placeholders_and_activates_after_write() {
    let (_dir, root) = test_root();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: \"\"\n",
    )
    .unwrap();
    fs::write(root.join(".env"), "").unwrap();
    seed_plugin(
        &root,
        "ownprov",
        Some(own_schema("ownprov", "Own Provider")),
        None,
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let own_state = Arc::new(Mutex::new(OwnState::default()));
    let state_clone = Arc::clone(&own_state);
    let mut registry = MemoryProviderRegistry::new();
    registry.register("ownprov", move || {
        Ok(Box::new(OwnProvider {
            name: "ownprov".to_owned(),
            state: Arc::clone(&state_clone),
        }))
    });
    state.dashboard.set_memory_registry(registry);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let url = format!("{base}/api/memory/providers/ownprov/config?surface=declared");

    let config: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    let fields = config["fields"].as_array().unwrap();
    let field = |key: &str| {
        fields
            .iter()
            .find(|field| field["key"] == key)
            .unwrap_or_else(|| panic!("missing field {key}"))
    };
    assert_eq!(field("apiKey")["value"], json!(""));
    assert_eq!(field("apiKey")["is_set"], json!(false));
    assert_eq!(field("workspace")["placeholder"], json!("hermes"));
    assert_eq!(field("workspace")["is_set"], json!(false));
    assert_eq!(field("saveMessages")["value"], json!("true"));

    // Secret + bool write goes through the provider, which owns the file layout.
    let response = client
        .put(&url)
        .json(&json!({"values": {"apiKey": "own-secret", "saveMessages": "false"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let config: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    assert!(!config.to_string().contains("own-secret"));
    let fields = config["fields"].as_array().unwrap();
    let api = fields
        .iter()
        .find(|field| field["key"] == "apiKey")
        .unwrap();
    assert_eq!(api["value"], json!(""));
    assert_eq!(api["is_set"], json!(true));
    let save = fields
        .iter()
        .find(|field| field["key"] == "saveMessages")
        .unwrap();
    assert_eq!(save["value"], json!("false"));
    assert_eq!(save["is_set"], json!(true));
    let workspace = fields
        .iter()
        .find(|field| field["key"] == "workspace")
        .unwrap();
    assert_eq!(workspace["placeholder"], json!("hermes"));
    assert_eq!(workspace["is_set"], json!(false));

    let stored: Value =
        serde_json::from_str(&fs::read_to_string(root.join("ownprov.json")).unwrap()).unwrap();
    assert_eq!(stored["hosts"]["hermes"]["saveMessages"], json!(false));
    assert_eq!(stored["hosts"]["hermes"]["apiKey"], json!("own-secret"));
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(env.contains("OWNPROV_API_KEY=own-secret"), "{env}");
    assert!(
        fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("provider: ownprov")
    );

    // Blank field clears the provider-owned key; baseUrl lives at the root block.
    client
        .put(&url)
        .json(&json!({"values": {"workspace": "myws", "baseUrl": "https://own.example.dev"}}))
        .send()
        .await
        .unwrap();
    client
        .put(&url)
        .json(&json!({"values": {"workspace": ""}}))
        .send()
        .await
        .unwrap();
    let stored: Value =
        serde_json::from_str(&fs::read_to_string(root.join("ownprov.json")).unwrap()).unwrap();
    assert_eq!(stored["baseUrl"], json!("https://own.example.dev"));
    assert!(stored["hosts"]["hermes"].get("workspace").is_none());
}

#[tokio::test]
async fn storage_provider_write_failures_fail_closed_without_saving_secrets() {
    let (_dir, root) = test_root();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: \"\"\n",
    )
    .unwrap();
    fs::write(root.join(".env"), "").unwrap();
    seed_plugin(
        &root,
        "ownprov",
        Some(own_schema("ownprov", "Own Provider")),
        None,
    );
    seed_plugin(
        &root,
        "nowriter",
        Some(own_schema("nowriter", "No Writer")),
        None,
    );
    seed_plugin(
        &root,
        "unreg",
        Some(own_schema("unreg", "Unregistered")),
        None,
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let own_state = Arc::new(Mutex::new(OwnState::default()));
    let state_clone = Arc::clone(&own_state);
    let mut registry = MemoryProviderRegistry::new();
    registry.register("ownprov", move || {
        Ok(Box::new(OwnProvider {
            name: "ownprov".to_owned(),
            state: Arc::clone(&state_clone),
        }))
    });
    let nowriter_state = Arc::new(Mutex::new(OwnState::default()));
    registry.register("nowriter", move || {
        let _ = &nowriter_state;
        Ok(Box::new(NoWriterProvider {
            name: "nowriter".to_owned(),
        }))
    });
    state.dashboard.set_memory_registry(registry);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // A corrupt provider-owned file is rejected before any secret or activation side effect.
    fs::write(root.join("ownprov.json"), "{not json").unwrap();
    let response = client
        .put(format!(
            "{base}/api/memory/providers/ownprov/config?surface=declared"
        ))
        .json(&json!({"values": {"workspace": "x", "apiKey": "should-not-save"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        fs::read_to_string(root.join("ownprov.json")).unwrap(),
        "{not json"
    );
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(!env.contains("OWNPROV_API_KEY"), "{env}");
    let config = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(!config.contains("provider: ownprov"), "{config}");

    // A provider rejecting the write is a 400 with no secret saved and no switch.
    fs::write(root.join("ownprov.json"), "{}").unwrap();
    own_state.lock().unwrap().fail_write = true;
    let response = client
        .put(format!(
            "{base}/api/memory/providers/ownprov/config?surface=declared"
        ))
        .json(&json!({"values": {"workspace": "x", "apiKey": "refused-secret"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(!env.contains("refused-secret"), "{env}");
    assert!(
        !fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("provider: ownprov")
    );

    // Server error while reading the panel -> 400; unregistered provider -> 503.
    own_state.lock().unwrap().fail_read = true;
    let read_error = client
        .get(format!(
            "{base}/api/memory/providers/ownprov/config?surface=declared"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(read_error.status(), StatusCode::BAD_REQUEST);
    own_state.lock().unwrap().fail_read = false;

    let unregistered = client
        .get(format!(
            "{base}/api/memory/providers/unreg/config?surface=declared"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(unregistered.status(), StatusCode::SERVICE_UNAVAILABLE);
    let unregistered_put = client
        .put(format!(
            "{base}/api/memory/providers/unreg/config?surface=declared"
        ))
        .json(&json!({"values": {"workspace": "x"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unregistered_put.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Default write_config_fields (no writer) -> 501, no secret saved.
    let no_writer = client
        .put(format!(
            "{base}/api/memory/providers/nowriter/config?surface=declared"
        ))
        .json(&json!({"values": {"workspace": "x", "apiKey": "nw-key"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_writer.status(), StatusCode::NOT_IMPLEMENTED);
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(!env.contains("NOWRITER_API_KEY"), "{env}");
    assert!(
        !fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("provider: nowriter")
    );

    // Parked providers are refused with a clear 503.
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nplugins:\n  disabled: [ownprov]\nmemory:\n  provider: \"\"\n",
    )
    .unwrap();
    let parked = client
        .get(format!(
            "{base}/api/memory/providers/ownprov/config?surface=declared"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(parked.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = parked.json().await.unwrap();
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("plugins.disabled"),
        "{body}"
    );

    // An unknown storage kind shows no panel and writes no stray file.
    seed_plugin(
        &root,
        "oddstore",
        Some(
            own_schema("oddstore", "Odd")
                .replace("\"storage\":\"provider\"", "\"storage\":\"retired_kind\""),
        ),
        None,
    );
    let panel: Value = client
        .get(format!(
            "{base}/api/memory/providers/oddstore/config?surface=declared"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(panel["fields"], json!([]));
    let write = client
        .put(format!(
            "{base}/api/memory/providers/oddstore/config?surface=declared"
        ))
        .json(&json!({"values": {"workspace": "x"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(write.status(), StatusCode::BAD_REQUEST);
    assert!(!root.join("oddstore").exists());
}

#[derive(Clone)]
struct LegacyProvider {
    name: String,
    schema: Vec<ProviderField>,
    saves: Arc<Mutex<Vec<Value>>>,
}

impl MemoryProvider for LegacyProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_available(&self) -> bool {
        true
    }

    fn get_config_schema(&self) -> Vec<ProviderField> {
        self.schema.clone()
    }

    fn save_config(&mut self, values: &Value, _hermes_home: &Path) -> Result<(), String> {
        self.saves.lock().unwrap().push(values.clone());
        Ok(())
    }
}

fn legacy_fields() -> Vec<ProviderField> {
    vec![
        field("api_key", KIND_SECRET, "", Some("LEGACY_API_KEY"), &[]),
        field("mode", KIND_SELECT, "one", None, &["one", "two"]),
        field("count", KIND_NUMBER, "1", None, &[]),
        field("save_messages", KIND_BOOL, "true", None, &[]),
        field("workspace", KIND_TEXT, "ws", None, &[]),
    ]
}

#[tokio::test]
async fn legacy_get_config_schema_panel_reads_writes_and_coerces_values() {
    let (_dir, root) = test_root();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: \"\"\n  legacy:\n    mode: two\n",
    )
    .unwrap();
    fs::write(root.join(".env"), "LEGACY_API_KEY=legacy-secret\n").unwrap();
    fs::create_dir_all(root.join("legacy")).unwrap();
    fs::write(
        root.join("legacy/config.json"),
        json!({"count": 3}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("legacy.json"),
        json!({"workspace": "file-ws"}).to_string(),
    )
    .unwrap();
    seed_plugin(
        &root,
        "legacy",
        None,
        Some(
            "name: legacy\nkind: memory\nrequires_env: [LEGACY_API_KEY]\npip_dependencies: [legacy-dep]\nexternal_dependencies:\n  - name: sidecar\n    check: echo ok\n    install: echo install\n",
        ),
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let saves = Arc::new(Mutex::new(Vec::new()));
    let saves_clone = Arc::clone(&saves);
    let mut registry = MemoryProviderRegistry::new();
    registry.register("legacy", move || {
        Ok(Box::new(LegacyProvider {
            name: "legacy".to_owned(),
            schema: legacy_fields(),
            saves: Arc::clone(&saves_clone),
        }))
    });
    state.dashboard.set_memory_registry(registry);
    let runner = Arc::new(FakeSetupRunner::new(vec![
        Ok(SetupCommandOutput {
            returncode: 0,
            stdout: "ok".to_owned(),
            stderr: String::new(),
        }),
        Ok(SetupCommandOutput {
            returncode: 0,
            stdout: "ok".to_owned(),
            stderr: String::new(),
        }),
    ]));
    state
        .dashboard
        .set_memory_setup_runner(Arc::clone(&runner) as Arc<dyn MemorySetupRunner>);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let config: Value = client
        .get(format!("{base}/api/memory/providers/legacy/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["name"], json!("legacy"));
    assert!(!config.to_string().contains("legacy-secret"));
    let fields = config["fields"].as_array().unwrap();
    let field = |key: &str| {
        fields
            .iter()
            .find(|field| field["key"] == key)
            .unwrap_or_else(|| panic!("missing field {key}"))
    };
    assert_eq!(field("api_key")["kind"], json!("secret"));
    assert_eq!(field("api_key")["value"], json!(""));
    assert_eq!(field("api_key")["is_set"], json!(true));
    assert_eq!(field("mode")["value"], json!("two"));
    assert_eq!(field("count")["value"], json!("3"));
    assert_eq!(field("save_messages")["kind"], json!("boolean"));
    assert_eq!(field("save_messages")["value"], json!(true));
    assert_eq!(field("workspace")["value"], json!("file-ws"));
    assert_eq!(config["setup"]["pip_dependencies"], json!(["legacy-dep"]));
    assert_eq!(
        config["setup"]["external_dependencies"][0]["name"],
        json!("sidecar")
    );
    assert!(
        config["setup"]["required_env"]
            .as_array()
            .unwrap()
            .contains(&json!("LEGACY_API_KEY"))
    );
    assert_eq!(config["setup"]["dependencies_installed"], json!(false));

    let response = client
        .put(format!("{base}/api/memory/providers/legacy/config"))
        .json(&json!({"values": {
            "api_key": "new-secret",
            "mode": "two",
            "count": "4",
            "save_messages": "false",
            "workspace": "myws"
        }}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["active"], json!("legacy"));
    let saved = saves.lock().unwrap().clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0],
        json!({
            "mode": "two",
            "count": 4,
            "save_messages": false,
            "workspace": "myws",
        })
    );
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(env.contains("LEGACY_API_KEY=new-secret"), "{env}");
    assert!(
        fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("provider: legacy")
    );

    // Invalid coercion is a 400 before the provider is called or the secret/env changes.
    let response = client
        .put(format!("{base}/api/memory/providers/legacy/config"))
        .json(&json!({"values": {"save_messages": "maybe", "api_key": "bad-secret"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(saves.lock().unwrap().len(), 1);
    let env = fs::read_to_string(root.join(".env")).unwrap();
    assert!(!env.contains("bad-secret"), "{env}");

    // Setup route persists values through the registered legacy provider and runs steps.
    let setup: Value = client
        .post(format!("{base}/api/memory/providers/legacy/setup"))
        .json(&json!({"values": {"workspace": "setup-ws"}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(setup["ok"], json!(true));
    assert_eq!(setup["executed"], json!(true));
    assert_eq!(setup["results"][1]["status"], json!("already_installed"));
    let saved = saves.lock().unwrap().clone();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[1]["workspace"], json!("setup-ws"));
}

struct FakeSetupRunner {
    calls: Mutex<Vec<SetupCommandRequest>>,
    responses: Mutex<VecDeque<Result<SetupCommandOutput, String>>>,
}

impl FakeSetupRunner {
    fn new(responses: Vec<Result<SetupCommandOutput, String>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        }
    }

    fn calls(&self) -> Vec<SetupCommandRequest> {
        self.calls.lock().unwrap().clone()
    }
}

impl MemorySetupRunner for FakeSetupRunner {
    fn run(&self, request: &SetupCommandRequest) -> Result<SetupCommandOutput, String> {
        self.calls.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(SetupCommandOutput {
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
    }
}

fn command_ok(returncode: i32, stdout: &str) -> Result<SetupCommandOutput, String> {
    Ok(SetupCommandOutput {
        returncode,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

#[tokio::test]
async fn setup_route_runs_declared_dependency_steps_through_injected_runner() {
    let (_dir, root) = test_root();
    fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    seed_plugin(
        &root,
        "harness",
        None,
        Some(
            "name: harness\nkind: memory\npip_dependencies: [dep-a]\nrequires_env: [HARNESS_KEY]\nexternal_dependencies:\n  - name: sidecar\n    check: \"check-sidecar --quiet\"\n    install: \"install-sidecar --yes\"\n  - name: ready\n    check: check-ready\n",
        ),
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let runner = Arc::new(FakeSetupRunner::new(vec![
        command_ok(1, "missing"),
        command_ok(0, "installed"),
        command_ok(0, "verified"),
        command_ok(0, "ready"),
    ]));
    state
        .dashboard
        .set_memory_setup_runner(Arc::clone(&runner) as Arc<dyn MemorySetupRunner>);
    let state_handle = state.clone();
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = reqwest::Client::new();
    let unauthorized = anonymous
        .post(format!("{base}/api/memory/providers/harness/setup"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let setup: Value = client
        .post(format!("{base}/api/memory/providers/harness/setup"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(setup["ok"], json!(true));
    assert_eq!(setup["provider"], json!("harness"));
    assert_eq!(setup["executed"], json!(true));
    let results = setup["results"].as_array().unwrap();
    let statuses: Vec<&str> = results
        .iter()
        .map(|row| row["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        vec![
            "not_run",
            "missing",
            "installed",
            "verified",
            "already_installed"
        ]
    );
    assert_eq!(results[0]["kind"], json!("pip"));
    assert_eq!(results[1]["kind"], json!("external_check"));
    assert_eq!(results[2]["kind"], json!("external_install"));
    assert_eq!(results[1]["stdout"], json!("missing"));
    let calls = runner.calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].command, "check-sidecar --quiet");
    assert!(!calls[0].shell && calls[0].timeout_secs == 20);
    assert_eq!(calls[1].command, "install-sidecar --yes");
    assert!(calls[1].shell && calls[1].timeout_secs == 300);
    assert_eq!(calls[2].command, "check-sidecar --quiet");
    assert_eq!(calls[3].command, "check-ready");

    // Failure path: check spawn error + failed install reports ok=false.
    state_handle
        .dashboard
        .set_memory_setup_runner(Arc::new(FakeSetupRunner::new(vec![
            Err("spawn failed".to_owned()),
            command_ok(1, "install failed"),
            command_ok(0, "ready"),
        ])) as Arc<dyn MemorySetupRunner>);
    let failed: Value = client
        .post(format!("{base}/api/memory/providers/harness/setup"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(failed["ok"], json!(false));
    let failed_results = failed["results"].as_array().unwrap();
    assert_eq!(failed_results[1]["status"], json!("missing"));
    assert!(
        failed_results[1]["stderr"]
            .as_str()
            .unwrap()
            .contains("spawn failed")
    );
    assert_eq!(failed_results[2]["status"], json!("failed"));
    assert_eq!(failed_results[3]["status"], json!("already_installed"));

    // Unregistered installed providers still refuse submitted values (existing contract).
    let values = client
        .post(format!("{base}/api/memory/providers/harness/setup"))
        .json(&json!({"values": {"workspace": "changed"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(values.status(), StatusCode::BAD_REQUEST);
    let unknown = client
        .post(format!("{base}/api/memory/providers/ghost/setup"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
}

struct FakeOAuthFlow {
    calls: Mutex<Vec<(String, PathBuf)>>,
}

impl MemoryProviderOAuthFlow for FakeOAuthFlow {
    fn status(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("status:{provider}"), profile.to_path_buf()));
        match provider {
            "broken" => Err(MemoryOAuthFlowError::Internal(
                "oauth backend exploded".to_owned(),
            )),
            "missing" => Err(MemoryOAuthFlowError::NotFound(
                "unknown memory provider 'missing'".to_owned(),
            )),
            _ => Ok(json!({"status": "pending", "provider": provider})),
        }
    }

    fn start(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("start:{provider}"), profile.to_path_buf()));
        match provider {
            "broken" => Err(MemoryOAuthFlowError::Internal(
                "oauth backend exploded".to_owned(),
            )),
            "missing" => Err(MemoryOAuthFlowError::NotFound(
                "unknown memory provider 'missing'".to_owned(),
            )),
            _ => Ok(json!({
                "status": "pending",
                "provider": provider,
                "auth_url": "https://loopback.example/oauth",
            })),
        }
    }
}

#[tokio::test]
async fn provider_oauth_status_and_start_routes_use_injected_seam() {
    let (_dir, root) = test_root();
    fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let flow = Arc::new(FakeOAuthFlow {
        calls: Mutex::new(Vec::new()),
    });
    state
        .dashboard
        .set_memory_oauth_driver(Arc::clone(&flow) as Arc<dyn MemoryProviderOAuthFlow>);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = reqwest::Client::new();

    let unauthorized = anonymous
        .get(format!("{base}/api/memory/providers/ownprov/oauth/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let status: Value = client
        .get(format!("{base}/api/memory/providers/ownprov/oauth/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["status"], json!("pending"));
    let started: Value = client
        .post(format!("{base}/api/memory/providers/ownprov/oauth/start"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["auth_url"], json!("https://loopback.example/oauth"));

    let internal = client
        .get(format!("{base}/api/memory/providers/broken/oauth/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(internal.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let not_found = client
        .post(format!("{base}/api/memory/providers/missing/oauth/start"))
        .send()
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    let invalid = client
        .get(format!("{base}/api/memory/providers/bad.name/oauth/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::NOT_FOUND);

    let calls = flow.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        vec![
            "status:ownprov",
            "start:ownprov",
            "status:broken",
            "start:missing"
        ]
    );
    assert!(calls.iter().all(|(_, home)| home == &root));
}

#[tokio::test]
async fn config_schema_exposes_dynamic_memory_provider_options() {
    let (_dir, root) = test_root();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: ghost\n",
    )
    .unwrap();
    seed_plugin(&root, "alpha", Some(own_schema("alpha", "Alpha")), None);
    seed_plugin(&root, "beta", Some(own_schema("beta", "Beta")), None);
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let schema: Value = client
        .get(format!("{base}/api/config/schema"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let provider = &schema["fields"]["memory.provider"];
    assert_eq!(provider["type"], json!("select"));
    assert_eq!(provider["options"], json!(["", "alpha", "beta", "ghost"]));
}

#[tokio::test]
async fn profile_create_and_rename_routes_invoke_provider_hooks_with_profile_secrets() {
    let (_dir, root) = test_root();
    fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));

    struct HookProv {
        events: Arc<Mutex<Vec<String>>>,
    }
    impl MemoryProvider for HookProv {
        fn name(&self) -> &str {
            "fake"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn on_profile_created(&mut self, profile_name: &str, hermes_home: &Path) {
            let secret = hermes_config::secret_scope::get_secret("PROBE_PROFILE_KEY");
            self.events.lock().unwrap().push(format!(
                "created:{profile_name}:{}:{secret:?}",
                hermes_home.display()
            ));
        }
        fn on_profile_renamed(&mut self, old_name: &str, new_name: &str, hermes_home: &Path) {
            let secret = hermes_config::secret_scope::get_secret("PROBE_PROFILE_KEY");
            self.events.lock().unwrap().push(format!(
                "renamed:{old_name}:{new_name}:{}:{secret:?}",
                hermes_home.display()
            ));
        }
    }

    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let events_for_factory = Arc::clone(&events);
    let mut registry = MemoryProviderRegistry::new();
    registry.register("fake", move || {
        Ok(Box::new(HookProv {
            events: Arc::clone(&events_for_factory),
        }))
    });
    state.dashboard.set_memory_registry(registry);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let source: Value = client
        .post(format!("{base}/api/profiles"))
        .json(&json!({"name": "source"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(source["ok"], json!(true));
    let state_root = fs::canonicalize(root.parent().unwrap().parent().unwrap()).unwrap();
    let source_dir = state_root.join("profiles/source");
    fs::write(
        source_dir.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: fake\n",
    )
    .unwrap();
    fs::write(
        source_dir.join(".env"),
        "PROBE_PROFILE_KEY=profile-secret\n",
    )
    .unwrap();

    let created: Value = client
        .post(format!("{base}/api/profiles"))
        .json(&json!({"name": "work", "clone_from": "source"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], json!(true));
    let renamed: Value = client
        .patch(format!("{base}/api/profiles/work"))
        .json(&json!({"new_name": "job"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed["ok"], json!(true));
    let work_dir = state_root.join("profiles/work").display().to_string();
    let job_dir = state_root.join("profiles/job").display().to_string();
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[
            format!("created:work:{work_dir}:Some(\"profile-secret\")"),
            format!("renamed:work:job:{job_dir}:Some(\"profile-secret\")"),
        ]
    );
}

struct FallbackProvider {
    available: Arc<Mutex<bool>>,
    schema: Vec<ProviderField>,
}

impl MemoryProvider for FallbackProvider {
    fn name(&self) -> &str {
        "fallback"
    }
    fn is_available(&self) -> bool {
        *self.available.lock().unwrap()
    }
    fn get_config_schema(&self) -> Vec<ProviderField> {
        self.schema.clone()
    }
    // default save_config => memory.<name> config fallback
}

#[tokio::test]
async fn legacy_provider_without_save_config_falls_back_to_config_and_rechecks_readiness() {
    let (_dir, root) = test_root();
    fs::write(
        root.join("config.yaml"),
        "model:\n  default: test-model\nmemory:\n  provider: \"\"\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let available = Arc::new(Mutex::new(false));
    let available_for_factory = Arc::clone(&available);
    let mut registry = MemoryProviderRegistry::new();
    registry.register("fallback", move || {
        Ok(Box::new(FallbackProvider {
            available: Arc::clone(&available_for_factory),
            schema: vec![field("workspace", KIND_TEXT, "ws", None, &[])],
        }))
    });
    state.dashboard.set_memory_registry(registry);
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Not ready after write: values persisted through the config fallback, but activation refused.
    let refused = client
        .put(format!("{base}/api/memory/providers/fallback/config"))
        .json(&json!({"values": {"workspace": "myws"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body: Value = refused.json().await.unwrap();
    assert!(
        body["detail"].as_str().unwrap().contains("not ready"),
        "{body}"
    );
    let config = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("workspace: myws"), "{config}");
    assert!(!config.contains("provider: fallback"), "{config}");

    // Ready after configuring: activation succeeds and the panel reads the config fallback.
    *available.lock().unwrap() = true;
    let saved = client
        .put(format!("{base}/api/memory/providers/fallback/config"))
        .json(&json!({"values": {"workspace": "ready-ws"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let config = fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("provider: fallback"), "{config}");
    assert!(config.contains("workspace: ready-ws"), "{config}");
    let panel: Value = client
        .get(format!("{base}/api/memory/providers/fallback/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let workspace = panel["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["key"] == "workspace")
        .unwrap();
    assert_eq!(workspace["value"], json!("ready-ws"));
}

struct PythonPreparingRunner {
    result: Mutex<Option<Result<String, String>>>,
}

impl MemorySetupRunner for PythonPreparingRunner {
    fn run(&self, _request: &SetupCommandRequest) -> Result<SetupCommandOutput, String> {
        Ok(SetupCommandOutput {
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    }

    fn prepare_python_dependencies(
        &self,
        _profile: &Path,
        _provider: &str,
        dependencies: &[String],
    ) -> Option<Result<String, String>> {
        assert_eq!(dependencies, ["py-dep"]);
        self.result.lock().unwrap().take()
    }
}

#[tokio::test]
async fn setup_python_dependency_seam_reports_status_and_failure() {
    let (_dir, root) = test_root();
    fs::write(root.join("config.yaml"), "model:\n  default: test-model\n").unwrap();
    seed_plugin(
        &root,
        "pyprov",
        None,
        Some("name: pyprov\nkind: memory\npip_dependencies: [py-dep]\n"),
    );
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    state
        .dashboard
        .set_memory_setup_runner(Arc::new(PythonPreparingRunner {
            result: Mutex::new(Some(Ok("restart_required".to_owned()))),
        }));
    let (base, _server) = spawn_gateway(state.clone()).await;
    let client = admin_client();
    let setup: Value = client
        .post(format!("{base}/api/memory/providers/pyprov/setup"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(setup["ok"], json!(true), "{setup}");
    assert_eq!(setup["executed"], json!(true));
    assert_eq!(setup["results"][0]["kind"], json!("pip"));
    assert_eq!(setup["results"][0]["status"], json!("restart_required"));

    state
        .dashboard
        .set_memory_setup_runner(Arc::new(PythonPreparingRunner {
            result: Mutex::new(Some(Err("dependency conflict".to_owned()))),
        }));
    let failed: Value = client
        .post(format!("{base}/api/memory/providers/pyprov/setup"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(failed["ok"], json!(false), "{failed}");
    assert_eq!(failed["results"][0]["status"], json!("failed"));
    assert!(
        failed["results"][0]["stderr"]
            .as_str()
            .unwrap()
            .contains("dependency conflict")
    );
}
