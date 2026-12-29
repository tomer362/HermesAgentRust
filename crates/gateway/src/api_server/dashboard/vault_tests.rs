//! Loopback HTTP tests for the authenticated dashboard credential-vault routes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::{Value, json};

use hermes_config::secret_sources::command::{CommandOutput, CommandRequest, CommandRunner};
use hermes_config::vault::{PreviewError, PreviewPageBackend, VaultRuntime};

use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};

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
async fn dashboard_vault_routes_manage_items_sources_lock_preview_and_audit_safely() {
    let (_dir, root) = test_root();
    let state_dir = root.parent().unwrap().parent().unwrap().to_path_buf();
    let bw = state_dir.join("fake-bw");
    std::fs::write(&bw, "#!/bin/sh\n").unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "model:\n  default: test-model\nvault:\n  onepassword:\n    enabled: false\n  bitwarden:\n    binary_path: {}\n",
            serde_json::to_string(&bw.display().to_string()).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(root.join(".env"), "").unwrap();

    let list_json = r#"[{"id":"item1","type":1,"name":"Example","login":{"username":"me@example.com","uris":[{"uri":"https://example.com"}]}}]"#;
    let runner = FakeRunner::new(vec![
        output(0, "bw-session-token\n", ""),
        output(0, list_json, ""),
    ]);
    let dashboard_state = dashboard(None);
    dashboard_state.set_vault_runtime(Arc::new(VaultRuntime::with_runner(runner.clone())));
    let page = FakePage::new("https://phish.example.com/");
    dashboard_state.set_vault_preview(page.clone());
    let state = test_state(&root, dashboard_state, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Every vault route is behind the dashboard auth gate.
    let anonymous = no_redirect_client();
    for (method, path) in [
        ("GET", "/api/vault"),
        ("GET", "/api/vault/sources"),
        ("POST", "/api/vault/items"),
        ("POST", "/api/vault/local/lock"),
    ] {
        let request = match method {
            "GET" => anonymous.get(format!("{base}{path}")),
            _ => anonymous.post(format!("{base}{path}")),
        };
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {path}"
        );
    }

    // Empty vault status + source rows.
    let response = client
        .get(format!("{base}/api/vault"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let empty: Value = response.json().await.unwrap();
    assert_eq!(empty["status"]["initialized"], false);
    assert_eq!(empty["items"], json!([]));
    let sources = empty["sources"].as_array().unwrap();
    assert!(
        sources
            .iter()
            .any(|row| row["name"] == "local" && row["enabled"] == true)
    );
    let bw_row = sources
        .iter()
        .find(|row| row["name"] == "bitwarden")
        .unwrap();
    assert_eq!(bw_row["installed"], true);
    assert_eq!(bw_row["enabled"], true);
    assert_eq!(bw_row["unlocked"], false);

    let secret = "s3cret-pw-9000";
    let response = client
        .post(format!("{base}/api/vault/items"))
        .json(&json!({
            "kind": "login",
            "label": "Example login",
            "origin": "https://example.com",
            "secret": {
                "identifier_type": "email",
                "identifier": "user@example.com",
                "password": secret,
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let added: Value = response.json().await.unwrap();
    let id = added["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("vault_"));
    assert!(!added.to_string().contains(secret));

    // Invalid add and validation error text never echo submitted secrets.
    let response = client
        .post(format!("{base}/api/vault/items"))
        .json(&json!({
            "kind": "login",
            "label": "no origin",
            "secret": {"identifier_type": "email", "identifier": "u@x", "password": secret}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.unwrap();
    assert!(!error.to_string().contains(secret));
    let malformed = client
        .post(format!("{base}/api/vault/items"))
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);

    // Metadata-only listing never contains the password.
    let vault: Value = client
        .get(format!("{base}/api/vault"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(vault["status"]["initialized"], true);
    assert_eq!(vault["status"]["item_count"], 1);
    let item = &vault["items"][0];
    assert_eq!(item["id"], id);
    assert_eq!(item["backend"], "local");
    assert_eq!(item["origin"], "https://example.com");
    assert_eq!(item["identifier"], "user@example.com");
    assert!(!vault.to_string().contains(secret));

    // Preview fill origin guard and metadata-only result.
    let response = client
        .post(format!("{base}/api/vault/preview/fill"))
        .json(&json!({"handle": id, "target": "pinned"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let refused: Value = response.json().await.unwrap();
    assert_eq!(refused["success"], false);
    assert_eq!(refused["error_type"], "origin_mismatch");
    assert!(page.evaluations.lock().unwrap().is_empty());
    *page.origin.lock().unwrap() = "https://example.com/signin".to_owned();
    let filled: Value = client
        .post(format!("{base}/api/vault/preview/fill"))
        .json(&json!({"handle": id, "target": "pinned"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        filled,
        json!({"success": true, "filled_fields": 2, "origin": "https://example.com"})
    );
    assert!(!filled.to_string().contains(secret));
    assert!(page.evaluations.lock().unwrap()[0].contains(secret));

    // Local lock marker blocks reads; unlock restores them.
    let locked = client
        .post(format!("{base}/api/vault/local/lock"))
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), StatusCode::OK);
    let vault: Value = client
        .get(format!("{base}/api/vault"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(vault["status"]["locked"], true);
    assert_eq!(vault["items"], json!([]));
    assert_eq!(
        vault["error"],
        "vault is locked; run `hermes vault unlock` first"
    );
    let unlocked = client
        .post(format!("{base}/api/vault/local/unlock"))
        .send()
        .await
        .unwrap();
    assert_eq!(unlocked.status(), StatusCode::OK);

    // External manager unlock consumes the master password in the child env only.
    let master = "master-password-9000";
    let response = client
        .post(format!("{base}/api/vault/unlock"))
        .json(&json!({"name": "bitwarden", "password": master}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let unlocked: Value = response.json().await.unwrap();
    assert_eq!(unlocked, json!({"name": "bitwarden", "unlocked": true}));
    assert!(!unlocked.to_string().contains(master));
    let requests = runner.seen.lock().unwrap().clone();
    assert_eq!(requests[0].args[0], "unlock");
    assert!(!requests[0].args.iter().any(|arg| arg.contains(master)));
    assert_eq!(
        requests[0].env.get("HERMES_BW_MASTER").map(String::as_str),
        Some(master)
    );

    let vault: Value = client
        .get(format!("{base}/api/vault"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        vault["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["backend"] == "bitwarden" && item["id"] == "bw:item1"),
        "{vault}"
    );
    let response = client
        .post(format!("{base}/api/vault/unlock"))
        .json(&json!({"name": "bitwarden", "password": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let locked = client
        .post(format!("{base}/api/vault/lock"))
        .json(&json!({"name": "bitwarden"}))
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), StatusCode::OK);
    let sources: Value = client
        .get(format!("{base}/api/vault/sources"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sources["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "bitwarden")
            .unwrap()["unlocked"],
        false
    );

    // Source toggle writes config; invalid names/body fail 400.
    let response = client
        .put(format!("{base}/api/vault/sources"))
        .json(&json!({"name": "bitwarden", "enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let config = hermes_config::document::parse_document(&raw).unwrap();
    assert_eq!(config["vault"]["bitwarden"]["enabled"], false);
    let response = client
        .put(format!("{base}/api/vault/sources"))
        .json(&json!({"name": "bitwarden", "enabled": "yes"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = client
        .put(format!("{base}/api/vault/sources"))
        .json(&json!({"name": "local", "enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Remove route + idempotent false.
    let removed: Value = client
        .delete(format!("{base}/api/vault/items/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed, json!({"removed": true}));
    let again: Value = client
        .delete(format!("{base}/api/vault/items/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again, json!({"removed": false}));

    // Audit rows carry metadata only: no passwords or master password.
    let audit = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    for event in [
        "\"event\":\"vault_add\"",
        "\"event\":\"vault_preview_fill\"",
        "\"event\":\"vault_local_lock\"",
        "\"event\":\"vault_unlock\"",
        "\"event\":\"vault_remove\"",
        "\"event\":\"vault_source_set\"",
    ] {
        assert!(audit.contains(event), "missing {event} in {audit}");
    }
    assert!(!audit.contains(secret), "{audit}");
    assert!(!audit.contains(master), "{audit}");
}
