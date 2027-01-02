//! End-to-end coverage for the concrete portal-backed connector RPC registry:
//! catalog/accounts/rename/remove/tools cache/policy get+set, connect operation status/wake/respond,
//! guest identity minting on a creating action, and the fail-closed default on a bare profile.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use hermes_rpc::{PortalConnectorRegistry, RpcServer};
use hermes_tools::hosted_connectors::{PortalHttpRequest, PortalHttpResponse, PortalTransport};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(async move {
            let _ = hermes_rpc::transport::serve_stdio(server, server_read, server_write).await;
        });
        let (client_read, client_write) = tokio::io::split(client_io);
        let mut wire = Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
        };
        let ready = wire.read_frame().await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        wire
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(&frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
    }

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a frame arrived");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return serde_json::from_str(line).expect("valid frame json");
        }
    }
}

#[derive(Clone, Default)]
struct QueueTransport {
    requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
    responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
}

impl QueueTransport {
    fn push(&self, status: u16, body: Value) {
        self.push_headers(status, body, BTreeMap::new());
    }

    fn push_headers(&self, status: u16, body: Value, headers: BTreeMap<String, String>) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Ok(PortalHttpResponse {
                status,
                headers,
                body,
            }));
    }

    fn requests(&self) -> Vec<PortalHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl PortalTransport for QueueTransport {
    fn send(&self, request: &PortalHttpRequest) -> Result<PortalHttpResponse, String> {
        self.requests.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err("unexpected request".to_owned()))
    }
}

fn jwt(claims: Value) -> String {
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let header = engine.encode(r#"{"alg":"none"}"#);
    let payload = engine.encode(claims.to_string());
    format!("{header}.{payload}.sig")
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn account_row(alias: &str) -> Value {
    json!({
        "connectionId": "ca_1",
        "connector": "gmail",
        "status": "active",
        "label": "work@example.com",
        "alias": alias,
        "active": true,
        "disabled": false,
        "createdAt": "2026-01-01",
        "updatedAt": "2026-01-02",
    })
}

#[tokio::test]
async fn portal_registry_wires_catalog_accounts_tools_policy_and_connect_operations() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let token = jwt(json!({"sub": "member-1", "exp": 9_999_999_999_i64, "managed_tools": true}));
    std::fs::write(
        root.join(".env"),
        format!("TOOL_GATEWAY_USER_TOKEN={token}\n"),
    )
    .unwrap();

    let transport = QueueTransport::default();
    let registry = PortalConnectorRegistry::new()
        .with_transport(Arc::new(transport.clone()))
        .with_clock(|| 1_000.0);
    let mut wire = Wire::connect(
        RpcServer::with_profile_backend(root.clone()).with_connector_registry(Arc::new(registry)),
    )
    .await;
    let account = json!({"owner": {"type": "account"}});

    // Gateway list -> contract rows.
    transport.push(
        200,
        json!({"items": [{
            "connector": "gmail",
            "enabled": true,
            "connected": true,
            "connectionStatus": "active",
            "statusReason": "ready",
            "disabledTools": ["send"],
        }]}),
    );
    let listed = wire.result("connectors.list", account.clone()).await;
    assert_eq!(
        listed,
        json!({"available": true, "connectors": [{
            "connector": "gmail",
            "enabled": true,
            "connected": true,
            "connection_status": "active",
            "status_reason": "ready",
            "gateway_disabled_tools": ["send"],
        }]})
    );

    // Connect opens an operation carrying the minted link/account; wake polls the account route.
    transport.push(
        200,
        json!({"results": [{
            "connector": "gmail",
            "status": "initiated",
            "connectUrl": "https://connect.example/gmail",
            "connectionId": "ca_1",
        }]}),
    );
    let connected = wire
        .result(
            "connectors.connect",
            json!({"owner": {"type": "account"}, "connectors": ["gmail"], "alias": "work"}),
        )
        .await;
    let op_id = connected["op_id"].as_str().unwrap().to_owned();
    assert_eq!(op_id.len(), 12);
    assert_eq!(connected["seq"], 1);
    assert_eq!(connected["settled"], false);
    assert_eq!(connected["deadline_at"], 1_600.0);
    assert_eq!(connected["targets"][0]["state"], "initiated");
    assert_eq!(connected["targets"][0]["resolved"], false);
    assert_eq!(connected["targets"][0]["alias"], "work");
    assert_eq!(
        connected["targets"][0]["connect_url"],
        "https://connect.example/gmail"
    );
    assert_eq!(connected["targets"][0]["connection_id"], "ca_1");
    assert_eq!(connected["targets"][0]["action"], "connect");

    let status = wire
        .result(
            "connectors.operation.status",
            json!({"owner": {"type": "account"}, "op_id": op_id}),
        )
        .await;
    assert_eq!(status["op_id"], op_id);
    assert_eq!(status["settled"], false);

    transport.push(
        200,
        json!({
            "connectionId": "ca_1",
            "connector": "gmail",
            "status": "active",
            "statusReason": "connected in browser",
            "label": "work@example.com",
            "alias": "work",
            "active": true,
            "createdAt": "2026-01-01",
            "updatedAt": "2026-01-02",
        }),
    );
    assert_eq!(
        wire.result(
            "connectors.operation.wake",
            json!({"owner": {"type": "account"}, "op_id": op_id}),
        )
        .await,
        json!({"status": "ok"})
    );
    let status = wire
        .result(
            "connectors.operation.status",
            json!({"owner": {"type": "account"}, "op_id": op_id}),
        )
        .await;
    assert_eq!(status["settled"], true);
    assert_eq!(status["settled_by"], "all_resolved");
    assert_eq!(status["targets"][0]["state"], "connected");
    assert_eq!(status["targets"][0]["resolved"], true);
    assert_eq!(status["targets"][0]["detail"], "connected in browser");

    // A second operation settles through connection.respond skipped.
    transport.push(
        200,
        json!({"results": [{
            "connector": "gmail",
            "status": "initiated",
            "connectUrl": "https://connect.example/gmail2",
            "connectionId": "ca_2",
        }]}),
    );
    let second = wire
        .result(
            "connectors.connect",
            json!({"owner": {"type": "account"}, "connectors": ["gmail"]}),
        )
        .await;
    let second_op = second["op_id"].as_str().unwrap().to_owned();
    let responded = wire
        .result(
            "connection.respond",
            json!({
                "owner": {"type": "account"},
                "op_id": second_op,
                "result": {"targets": [{"name": "gmail", "status": "skipped"}]},
            }),
        )
        .await;
    assert_eq!(responded, json!({"status": "ok", "settled": true}));
    let status = wire
        .result(
            "connectors.operation.status",
            json!({"owner": {"type": "account"}, "op_id": second_op}),
        )
        .await;
    assert_eq!(status["targets"][0]["state"], "skipped");

    // Catalog uses the authenticated member route and normalizes rows.
    transport.push(
        200,
        json!({"connectors": [{
            "slug": "gmail",
            "name": "Gmail",
            "description": "Mail",
            "category": "Email",
            "logoUrl": "https://logo.example/gmail.png",
        }]}),
    );
    let catalog = wire.result("connectors.catalog", json!({})).await;
    assert_eq!(
        catalog,
        json!({"connectors": [{
            "slug": "gmail",
            "name": "Gmail",
            "description": "Mail",
            "category": "Email",
            "logo_url": "https://logo.example/gmail.png",
        }]})
    );

    // Accounts list/filter, rename and remove map to contract rows.
    transport.push(200, json!({"accounts": [account_row("work")]}));
    transport.push(200, json!({"accounts": [account_row("work")]}));
    let accounts = wire
        .result("connectors.accounts", json!({"connector": "gmail"}))
        .await;
    assert_eq!(
        accounts["accounts"][0],
        json!({
            "connection_id": "ca_1",
            "connector": "gmail",
            "status": "active",
            "status_reason": null,
            "label": "work@example.com",
            "alias": "work",
            "active": true,
            "disabled": false,
            "created_at": "2026-01-01",
            "updated_at": "2026-01-02",
        })
    );
    let filtered = wire
        .result("connectors.accounts", json!({"connector": "notion"}))
        .await;
    assert_eq!(filtered, json!({"accounts": []}));

    transport.push(200, account_row("home"));
    let renamed = wire
        .result(
            "connectors.accounts.rename",
            json!({"connection_id": "ca_1", "alias": "home"}),
        )
        .await;
    assert_eq!(renamed["alias"], "home");
    assert_eq!(renamed["connection_id"], "ca_1");

    transport.push(
        200,
        json!({"connectionId": "ca_1", "connector": "gmail", "status": "removed"}),
    );
    let removed = wire
        .result(
            "connectors.accounts.remove",
            json!({"connection_id": "ca_1"}),
        )
        .await;
    assert_eq!(
        removed,
        json!({"connection_id": "ca_1", "connector": "gmail", "status": "removed"})
    );

    // Tools: first network fetch caches by member sub, second call hits cache, refresh revalidates 304.
    transport.push(
        200,
        json!({
            "connector": "gmail",
            "toolkitVersion": "v1",
            "etag": "e1",
            "tools": [{
                "slug": "send",
                "name": "Send",
                "description": "Send mail",
                "facet": "write",
                "hints": [],
                "categories": ["Mail"],
                "noAuth": false,
                "deprecated": false,
            }],
        }),
    );
    let first = wire
        .result("connectors.tools", json!({"slug": "gmail"}))
        .await;
    assert_eq!(first["source"], "network");
    assert_eq!(first["stale"], false);
    assert_eq!(first["fetched_at"], 1_000.0);
    assert_eq!(first["tools"][0]["categories"], json!(["mail"]));
    let cached = wire
        .result("connectors.tools", json!({"slug": "gmail"}))
        .await;
    assert_eq!(cached["source"], "cache");
    transport.push(304, Value::Null);
    let revalidated = wire
        .result(
            "connectors.tools",
            json!({"slug": "gmail", "refresh": true}),
        )
        .await;
    assert_eq!(revalidated["source"], "revalidated");
    assert_eq!(revalidated["etag"], "e1");
    let requests = transport.requests();
    let tools_requests: Vec<&PortalHttpRequest> = requests
        .iter()
        .filter(|request| request.url.ends_with("/api/v1/connectors/gmail/tools"))
        .collect();
    assert_eq!(tools_requests.len(), 2);
    assert!(!tools_requests[0].headers.contains_key("If-None-Match"));
    assert_eq!(tools_requests[1].headers["If-None-Match"], "e1");

    // Policy get transforms portal tool rules into contract lists; policy set composes the member write.
    let policy = json!({
        "layers": [{
            "kind": "member",
            "id": "m1",
            "revision": "rev1",
            "body": {"mode": "allow", "connectors": ["gmail"], "tools": {"gmail": {"disable": ["send"]}}},
        }],
        "effective": {
            "version": 1,
            "revision": "rev1",
            "issuedAtMs": 1_700_000_000_000_i64,
            "mode": "allow",
            "connectors": ["gmail"],
            "tools": {"gmail": {"disable": ["send"]}},
            "tags": null,
        },
    });
    transport.push(200, policy.clone());
    let got = wire.result("connectors.policy.get", json!({})).await;
    assert_eq!(
        got["layers"][0],
        json!({
            "kind": "member",
            "revision": "rev1",
            "body": {"mode": "allow", "connectors": ["gmail"], "tools": {"gmail": ["send"]}, "tags": null},
        })
    );
    assert_eq!(got["effective"]["issued_at_ms"], 1_700_000_000_000_i64);
    assert_eq!(got["effective"]["tools"], json!({"gmail": ["send"]}));

    transport.push(200, policy);
    transport.push(
        200,
        json!({
            "revision": "rev2",
            "effective": {
                "version": 1,
                "revision": "rev2",
                "issuedAtMs": 1_700_000_000_001_i64,
                "mode": "deny-all",
            },
        }),
    );
    let written = wire
        .result(
            "connectors.policy.set",
            json!({
                "change": {"type": "connector", "connector": "gmail", "enabled": false},
                "expected_revision": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            }),
        )
        .await;
    assert_eq!(written["revision"], "rev2");
    assert_eq!(written["effective"]["mode"], "deny-all");
    assert_eq!(written["effective"]["issued_at_ms"], 1_700_000_000_001_i64);
    let requests = transport.requests();
    let put = requests
        .iter()
        .find(|request| request.method == "PUT")
        .unwrap();
    assert!(put.url.ends_with("/api/v1/connectors/policy"));
    assert_eq!(
        put.body,
        Some(json!({
            "scope": "member",
            "connectors": [],
            "expectedRevision": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        }))
    );

    // Unknown/mismatched owners cannot read another operation.
    let none = wire
        .error(
            "connectors.operation.status",
            json!({"owner": {"type": "session", "session_id": "other"}, "op_id": op_id}),
        )
        .await;
    assert!(none["code"] == 4001 || none["code"] == 4004, "{none}");
}

#[tokio::test]
async fn portal_registry_mints_guest_identity_on_first_creating_action() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(root.join("config.yaml"), "nous:\n  guest: true\n").unwrap();
    let transport = QueueTransport::default();
    let registry = PortalConnectorRegistry::new()
        .with_transport(Arc::new(transport.clone()))
        .with_clock(|| 1_000.0);
    let mut wire = Wire::connect(
        RpcServer::with_profile_backend(root.clone()).with_connector_registry(Arc::new(registry)),
    )
    .await;
    // Read-only operations never mint: accounts answers empty without a token.
    let accounts = wire.result("connectors.accounts", json!({})).await;
    assert_eq!(accounts, json!({"accounts": []}));
    assert_eq!(transport.requests().len(), 0);

    transport.push(200, json!({"user_id": "u1", "token": "anon_secret"}));
    let access = jwt(json!({
        "exp": 9_999_999_999_i64,
        "account_tier": "anonymous",
        "scope": "connectors:invoke",
    }));
    transport.push(200, json!({"access_token": access, "expires_in": 900}));
    transport.push(200, account_row("home"));
    let renamed = wire
        .result(
            "connectors.accounts.rename",
            json!({"connection_id": "ca_1", "alias": "home"}),
        )
        .await;
    assert_eq!(renamed["alias"], "home");
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].url.ends_with("/api/anonymous/create"));
    assert!(requests[1].url.ends_with("/api/anonymous/token"));
    assert_eq!(requests[1].body.as_ref().unwrap()["token"], "anon_secret");
    assert!(
        requests[2]
            .url
            .ends_with("/api/v1/connectors/accounts/ca_1")
    );
    assert_eq!(
        requests[2].headers["Authorization"],
        "Bearer ".to_owned() + access.as_str()
    );
    let store: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("auth.json")).unwrap()).unwrap();
    assert_eq!(store["providers"]["nous"]["auth_method"], "anonymous");
    assert_eq!(
        store["providers"]["nous"]["connectors_token"]["access_token"],
        access
    );
}

#[tokio::test]
async fn default_portal_registry_stays_fail_closed_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root)).await;
    let account = json!({"owner": {"type": "account"}});
    assert_eq!(
        wire.result("connectors.list", account).await,
        json!({"available": false, "connectors": []})
    );
    assert_eq!(
        wire.error("connectors.catalog", json!({})).await["code"],
        4031
    );
    assert_eq!(
        wire.error("connectors.policy.get", json!({})).await["code"],
        4031
    );
}
