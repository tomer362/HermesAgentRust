//! JSON-RPC vault method tests (`vault.list/add/remove/sources/source.set/unlock/lock/preview.fill`).
//!
//! Deterministic: temp profiles, an injected in-memory page backend and an injected command runner;
//! no network, real keychain or sleeps.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use hermes_config::secret_sources::command::{CommandOutput, CommandRequest, CommandRunner};
use hermes_config::vault::{PreviewError, PreviewPageBackend, VaultRuntime, VaultStore};
use hermes_rpc::RpcServer;
use serde_json::{Value, json};

fn write_fixture(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, r#"[{"reply": {"type": "text", "chunks": []}}]"#).unwrap();
    path
}

fn seed_config(root: &std::path::Path, config: &str) {
    std::fs::write(root.join("config.yaml"), config).unwrap();
    std::fs::write(root.join(".env"), "").unwrap();
}

async fn dispatch(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    server
        .dispatch(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await
        .expect("response frame")
}

async fn result(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let frame = dispatch(server, id, method, params).await;
    assert!(frame.get("error").is_none(), "{method} failed: {frame}");
    frame["result"].clone()
}

async fn error(server: &RpcServer, id: u64, method: &str, params: Value) -> Value {
    let frame = dispatch(server, id, method, params).await;
    frame
        .get("error")
        .cloned()
        .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
}

struct FakePage {
    origin: Mutex<String>,
    evaluations: Mutex<Vec<String>>,
}

impl FakePage {
    fn new(origin: &str) -> Arc<Self> {
        Arc::new(Self {
            origin: Mutex::new(origin.to_owned()),
            evaluations: Mutex::new(Vec::new()),
        })
    }
}

impl PreviewPageBackend for FakePage {
    fn page_origin(&self, _target: &str) -> Result<String, PreviewError> {
        Ok(self.origin.lock().unwrap().clone())
    }

    fn evaluate(&self, _target: &str, expression: &str) -> Result<Value, PreviewError> {
        self.evaluations.lock().unwrap().push(expression.to_owned());
        Ok(Value::String(
            json!({
                "origin": "https://example.com",
                "filled_fields": ["identifier", "password"],
                "identifier_filled": true,
            })
            .to_string(),
        ))
    }
}

struct FakeRunner {
    replies: Mutex<VecDeque<CommandOutput>>,
    seen: Mutex<Vec<CommandRequest>>,
}

impl FakeRunner {
    fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl CommandRunner for FakeRunner {
    fn run(&self, request: &CommandRequest) -> CommandOutput {
        self.seen.lock().unwrap().push(request.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| CommandOutput {
                status: 1,
                stdout: Vec::new(),
                stderr: b"failure".to_vec(),
                timed_out: false,
                stdout_capped: false,
                stderr_capped: false,
                spawn_error: None,
            })
    }
}

fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
    CommandOutput {
        status,
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
        timed_out: false,
        stdout_capped: false,
        stderr_capped: false,
        spawn_error: None,
    }
}

#[tokio::test]
async fn vault_rpc_lifecycle_preview_and_secret_hygiene() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    seed_config(
        &root,
        "model:\n  default: test\nvault:\n  onepassword:\n    enabled: false\n  bitwarden:\n    enabled: false\n",
    );
    let fixture = write_fixture(&dir);
    let page = FakePage::new("https://phish.example.com/login");
    let server = RpcServer::with_fixture(root.clone(), fixture).with_vault_preview(page.clone());
    let password = "s3cret-pw-9000";

    // Add validation errors are clean (code 5095) and never echo secret values.
    let invalid = error(
        &server,
        1,
        "vault.add",
        json!({
            "kind": "login",
            "label": "no origin",
            "secret": {
                "identifier_type": "email",
                "identifier": "me@example.com",
                "password": password,
            }
        }),
    )
    .await;
    assert_eq!(invalid["code"], 5095);
    assert!(!invalid.to_string().contains(password));
    let missing_secret = error(
        &server,
        2,
        "vault.add",
        json!({"kind": "login", "label": "x"}),
    )
    .await;
    assert_eq!(missing_secret["code"], 5095);
    let bad_kind = error(
        &server,
        3,
        "vault.add",
        json!({"kind": "wat", "label": "x", "secret": {"password": password}}),
    )
    .await;
    assert_eq!(bad_kind["code"], 5095);
    assert!(!bad_kind.to_string().contains(password));

    let added = result(
        &server,
        4,
        "vault.add",
        json!({
            "kind": "login",
            "label": "Example login",
            "origin": "https://example.com",
            "secret": {
                "identifier_type": "email",
                "identifier": "user@example.com",
                "password": password,
            }
        }),
    )
    .await;
    let id = added["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("vault_"));
    assert!(!added.to_string().contains(password));

    // Metadata-only listing: identifier is metadata, password is never present.
    let listed = result(&server, 5, "vault.list", json!({})).await;
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["id"], id);
    assert_eq!(item["backend"], "local");
    assert_eq!(item["kind"], "login");
    assert_eq!(item["label"], "Example login");
    assert_eq!(item["origin"], "https://example.com");
    assert_eq!(item["identifier"], "user@example.com");
    assert_eq!(item["identifier_type"], "email");
    assert!(
        item["created_at"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );
    assert!(!listed.to_string().contains(password));
    assert!(!listed.to_string().contains("\"password\""));

    // Sources include the local vault and both external manager rows.
    let sources = result(&server, 6, "vault.sources", json!({})).await;
    let rows = sources["sources"].as_array().unwrap();
    let local = rows.iter().find(|row| row["name"] == "local").unwrap();
    assert_eq!(local["enabled"], true);
    assert_eq!(local["needs_unlock"], false);
    assert!(rows.iter().any(|row| row["name"] == "onepassword"));
    assert!(rows.iter().any(|row| row["name"] == "bitwarden"));

    // Preview fill refuses another origin BEFORE evaluating/filling, without leaking the password.
    let refused = result(
        &server,
        7,
        "vault.preview.fill",
        json!({"handle": id, "target": "pinned-by-renderer"}),
    )
    .await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["error_type"], "origin_mismatch");
    assert!(page.evaluations.lock().unwrap().is_empty());
    assert!(!refused.to_string().contains(password));

    // A pinned page on the saved origin fills identifier+password; result carries counts only.
    *page.origin.lock().unwrap() = "https://example.com/signin".to_owned();
    let filled = result(
        &server,
        8,
        "vault.preview.fill",
        json!({"handle": id, "target": "pinned-by-renderer"}),
    )
    .await;
    assert_eq!(
        filled,
        json!({"success": true, "filled_fields": 2, "origin": "https://example.com"})
    );
    assert!(!filled.to_string().contains(password));
    assert_eq!(page.evaluations.lock().unwrap().len(), 1);
    assert!(page.evaluations.lock().unwrap()[0].contains(password));
    let missing_handle = error(
        &server,
        9,
        "vault.preview.fill",
        json!({"handle": "vault_missing", "target": "pinned-by-renderer"}),
    )
    .await;
    assert_eq!(missing_handle["code"], 5095);
    let missing_target = error(&server, 10, "vault.preview.fill", json!({"handle": id})).await;
    assert_eq!(missing_target["code"], 5095);

    // Remove is idempotent and missing id is rejected.
    assert_eq!(
        result(&server, 11, "vault.remove", json!({"id": id})).await,
        json!({"removed": true})
    );
    assert_eq!(
        result(&server, 12, "vault.remove", json!({"id": id})).await,
        json!({"removed": false})
    );
    let no_id = error(&server, 13, "vault.remove", json!({})).await;
    assert_eq!(no_id["code"], 5095);
    assert_eq!(
        result(&server, 14, "vault.list", json!({})).await["items"],
        json!([])
    );

    // Locking the local vault fails list closed without leaking values.
    VaultStore::new(&root).lock().unwrap();
    let locked = error(&server, 15, "vault.list", json!({})).await;
    assert_eq!(locked["code"], 5095);
    assert!(locked["message"].as_str().unwrap().contains("locked"));
    VaultStore::new(&root).unlock().unwrap();

    // Default preview backend fails closed with fixed safe text.
    let default_server = RpcServer::with_fixture(root.clone(), write_fixture(&dir));
    let added = result(
        &default_server,
        16,
        "vault.add",
        json!({
            "kind": "login",
            "label": "Second",
            "origin": "https://example.com",
            "secret": {"identifier_type": "email", "identifier": "u@example.com", "password": password}
        }),
    )
    .await;
    let unavailable = result(
        &default_server,
        17,
        "vault.preview.fill",
        json!({"handle": added["id"], "target": "tab"}),
    )
    .await;
    assert_eq!(unavailable["success"], false);
    assert_eq!(unavailable["error_type"], "preview_unavailable");
    assert!(!unavailable.to_string().contains(password));
}

#[tokio::test]
async fn vault_rpc_external_manager_unlock_list_lock_and_source_toggle() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let bw = dir.path().join("bw");
    std::fs::write(&bw, "#!/bin/sh\n").unwrap();
    seed_config(
        &root,
        &format!(
            "model:\n  default: test\nvault:\n  onepassword:\n    enabled: false\n  bitwarden:\n    binary_path: {}\n",
            bw.display()
        ),
    );
    let list_json = r#"[{"id":"item1","type":1,"name":"Example","creationDate":"2026-01-01T00:00:00Z","login":{"username":"me@example.com","uris":[{"uri":"https://example.com/login"}]}}]"#;
    let runner = FakeRunner::new(vec![
        output(0, "bw-session-token\n", ""),
        output(0, list_json, ""),
        output(0, list_json, ""),
        output(0, list_json, ""),
        output(0, "correct-horse-battery\n", ""),
    ]);
    let runtime = Arc::new(VaultRuntime::with_runner(runner.clone()));
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root.clone(), fixture).with_vault_runtime(runtime);

    let sources = result(&server, 1, "vault.sources", json!({})).await;
    let bitwarden = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "bitwarden")
        .unwrap();
    assert_eq!(bitwarden["installed"], true);
    assert_eq!(bitwarden["enabled"], true);
    assert_eq!(bitwarden["unlocked"], false);

    let master = "master-password-9000";
    let unlocked = result(
        &server,
        2,
        "vault.unlock",
        json!({"name": "bitwarden", "password": master}),
    )
    .await;
    assert_eq!(unlocked, json!({"name": "bitwarden", "unlocked": true}));
    let requests = runner.seen.lock().unwrap().clone();
    assert_eq!(requests[0].args[0], "unlock");
    assert!(!requests[0].args.iter().any(|arg| arg.contains(master)));
    assert_eq!(
        requests[0].env.get("HERMES_BW_MASTER").map(String::as_str),
        Some(master)
    );
    let missing_password = error(
        &server,
        3,
        "vault.unlock",
        json!({"name": "bitwarden", "password": ""}),
    )
    .await;
    assert_eq!(missing_password["code"], 5095);
    let unknown_source = error(
        &server,
        4,
        "vault.unlock",
        json!({"name": "local", "password": master}),
    )
    .await;
    assert_eq!(unknown_source["code"], 5095);

    let listed = result(&server, 5, "vault.list", json!({})).await;
    let item = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["backend"] == "bitwarden")
        .expect("bitwarden item");
    assert_eq!(item["id"], "bw:item1");
    assert_eq!(item["origin"], "https://example.com");
    assert_eq!(item["identifier"], "me@example.com");
    assert!(!listed.to_string().contains("correct-horse-battery"));
    assert!(!listed.to_string().contains(master));

    // Locking forgets the session token.
    assert_eq!(
        result(&server, 6, "vault.lock", json!({"name": "bitwarden"})).await,
        json!({"locked": true})
    );
    let sources = result(&server, 7, "vault.sources", json!({})).await;
    let bitwarden = sources["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "bitwarden")
        .unwrap();
    assert_eq!(bitwarden["unlocked"], false);
    let locked_list = result(&server, 8, "vault.list", json!({})).await;
    assert_eq!(locked_list["items"], json!([]));

    // Disabling persists the opt-out and leaves the manager unlocked=false; enabling clears it.
    let disabled = result(
        &server,
        9,
        "vault.source.set",
        json!({"name": "bitwarden", "enabled": false}),
    )
    .await;
    assert_eq!(disabled, json!({"name": "bitwarden", "enabled": false}));
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let config = hermes_config::document::parse_document(&raw).unwrap();
    assert_eq!(config["vault"]["bitwarden"]["enabled"], false);
    let sources = result(&server, 10, "vault.sources", json!({})).await;
    assert_eq!(
        sources["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "bitwarden")
            .unwrap()["enabled"],
        false
    );
    let enabled = result(
        &server,
        11,
        "vault.source.set",
        json!({"name": "bitwarden", "enabled": true}),
    )
    .await;
    assert_eq!(enabled, json!({"name": "bitwarden", "enabled": true}));
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let config = hermes_config::document::parse_document(&raw).unwrap();
    assert!(config["vault"]["bitwarden"].get("enabled").is_none());
    let invalid_source = error(
        &server,
        12,
        "vault.source.set",
        json!({"name": "local", "enabled": false}),
    )
    .await;
    assert_eq!(invalid_source["code"], 5095);

    // A hand-edited scalar `vault: true` is coerced before the opt-out is written.
    std::fs::write(root.join("config.yaml"), "vault: true\n# keep me\n").unwrap();
    let coerced = result(
        &server,
        13,
        "vault.source.set",
        json!({"name": "bitwarden", "enabled": false}),
    )
    .await;
    assert_eq!(coerced["enabled"], false);
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let config = hermes_config::document::parse_document(&raw).unwrap();
    assert_eq!(config["vault"]["bitwarden"]["enabled"], false);
    assert!(raw.contains("# keep me"));
}
