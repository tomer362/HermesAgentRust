//! Depth slice 2 coverage: concrete hosted connector portal/gateway client, desktop card watcher,
//! onboarding observe/install-flag/guidance/localized copy, and session platform toolset folding.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_runtime::ToolDispatcher;
use hermes_tools::connections::{ConnectionWatch, ConnectionsTool, HostedConnectors, HostedTarget};
use hermes_tools::desktop_ui::{DesktopBackend, WorkspaceMove};
use hermes_tools::dispatcher::platform_default_toolsets_for_profile;
use hermes_tools::hosted_connectors::{
    PortalHostedConnectors, PortalHttpRequest, PortalHttpResponse, PortalTransport, nous_token,
};
use hermes_tools::setup_beat::{self, Facts, SetupBeatTool};
use hermes_tools::toolset_scope::{
    apply_session_toolset_folds, onboarding_chat_toolsets, session_platform_tool_drops,
};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct QueueTransport {
    requests: Arc<Mutex<Vec<PortalHttpRequest>>>,
    responses: Arc<Mutex<VecDeque<Result<PortalHttpResponse, String>>>>,
}

impl QueueTransport {
    fn push(&self, status: u16, body: Value) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Ok(PortalHttpResponse {
                status,
                headers: Default::default(),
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

fn portal(transport: &QueueTransport) -> PortalHostedConnectors {
    PortalHostedConnectors::with_seams(
        "https://connector-gateway.example",
        "https://portal.example",
        || Some("tok-123".to_owned()),
        Arc::new(transport.clone()),
    )
}

#[derive(Clone, Default)]
struct FakeCardDesktop {
    replies: Arc<Mutex<VecDeque<Option<Value>>>>,
    cards: Arc<Mutex<Vec<Value>>>,
}

impl FakeCardDesktop {
    fn with_reply(reply: Option<Value>) -> Self {
        let desktop = Self::default();
        desktop.replies.lock().unwrap().push_back(reply);
        desktop
    }

    fn last_card(&self) -> Value {
        self.cards.lock().unwrap().last().cloned().unwrap()
    }
}

impl DesktopBackend for FakeCardDesktop {
    fn available(&self) -> bool {
        true
    }

    fn request(&self, method: &str, _payload: Value) -> Result<Option<Value>, String> {
        if method == "set_theme" {
            return Ok(Some(json!({"applied": {"accent": "violet"}})));
        }
        Err("the desktop renderer is not attached".to_owned())
    }

    fn connection_card(&self, payload: Value) -> Result<Option<Value>, String> {
        self.cards.lock().unwrap().push(payload);
        Ok(self.replies.lock().unwrap().pop_front().flatten())
    }

    fn move_workspace(
        &self,
        _task_id: &str,
        _path: &str,
        _name: &str,
    ) -> Result<WorkspaceMove, String> {
        Ok(WorkspaceMove::NotMoved("not moved".to_owned()))
    }
}

#[test]
fn portal_client_paginates_lists_and_sends_bearer_headers() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "items": [{"connector": "gmail", "enabled": true, "connected": false}],
            "nextCursor": "c2",
        }),
    );
    transport.push(
        200,
        json!({
            "items": [{"connector": "linear", "enabled": true, "connected": true}],
        }),
    );
    let client = portal(&transport);
    assert!(client.available());
    let items = client.list_connectors().unwrap();
    assert_eq!(items.len(), 2);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.ends_with("/v1/connectors?limit=50"));
    assert!(requests[1].url.ends_with("&cursor=c2"));
    assert_eq!(
        requests[0].headers.get("Authorization").unwrap(),
        "Bearer tok-123"
    );
    assert!(
        requests[0]
            .headers
            .get("User-Agent")
            .unwrap()
            .starts_with("hermes-agent/")
    );

    // Missing bearer fails closed.
    let unavailable = PortalHostedConnectors::with_seams(
        "https://connector-gateway.example",
        "https://portal.example",
        || None,
        Arc::new(transport.clone()),
    );
    assert!(!unavailable.available());
}

#[test]
fn portal_status_merges_accounts_alias_label_and_retired() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "items": [
                {"connector": "gmail", "enabled": true, "connected": true},
                {"connector": "linear", "enabled": true, "connected": false},
            ],
        }),
    );
    transport.push(
        200,
        json!({
            "accounts": [
                {
                    "connectionId": "ca_1",
                    "connector": "gmail",
                    "status": "active",
                    "label": "work@example.com",
                    "alias": "work",
                    "active": true,
                    "disabled": false,
                },
                {
                    "connectionId": "ca_2",
                    "connector": "gmail",
                    "status": "inactive",
                    "label": "old@example.com",
                    "alias": "old",
                    "active": false,
                    "disabled": true,
                },
            ],
        }),
    );
    let tool = ConnectionsTool::new(Path::new("/tmp/no-profile"))
        .with_hosted(Arc::new(portal(&transport)));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({"action": "status"}))).unwrap();
    let connectors = out["connectors"].as_array().unwrap();
    assert_eq!(connectors.len(), 2);
    let accounts = connectors[0]["accounts"].as_array().unwrap();
    assert_eq!(accounts[0]["alias"], "work");
    assert_eq!(accounts[0]["label"], "work@example.com");
    assert_eq!(accounts[0]["status"], "active");
    assert_eq!(accounts[0]["active"], true);
    assert!(accounts[0].get("retired").is_none());
    assert_eq!(accounts[1]["retired"], true);
    assert_eq!(connectors[1]["accounts"], json!([]));

    // A portal accounts failure still answers with the connector list alone.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({"items": [{"connector": "gmail", "connected": false}]}),
    );
    transport.push(500, json!({"error": {"code": "DOWN", "message": "down"}}));
    let tool = ConnectionsTool::new(Path::new("/tmp/no-profile"))
        .with_hosted(Arc::new(portal(&transport)));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({"action": "status"}))).unwrap();
    assert_eq!(
        out["connectors"],
        json!([{"connector": "gmail", "connected": false}])
    );
}

#[test]
fn portal_rename_resolves_alias_and_label_with_tool_errors() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "accounts": [{
                "connectionId": "ca/1",
                "connector": "gmail",
                "status": "active",
                "label": "work@example.com",
                "alias": "work",
                "active": true,
                "createdAt": "2026-01-01",
                "updatedAt": "2026-01-01",
            }],
        }),
    );
    transport.push(
        200,
        json!({
            "connectionId": "ca/1",
            "connector": "gmail",
            "status": "active",
            "label": "work@example.com",
            "alias": "home",
            "active": true,
            "createdAt": "2026-01-01",
            "updatedAt": "2026-01-02",
        }),
    );
    let client = portal(&transport);
    let renamed = client.rename("gmail", "work", "home").unwrap();
    assert_eq!(renamed["renamed"]["alias"], "home");
    assert_eq!(renamed["renamed"]["connector"], "gmail");
    assert!(renamed["notice"].as_str().unwrap().contains("'home'"));
    let requests = transport.requests();
    assert_eq!(requests[1].method, "PATCH");
    assert!(
        requests[1]
            .url
            .ends_with("/api/v1/connectors/accounts/ca%2F1")
    );
    assert_eq!(requests[1].body, Some(json!({"alias": "home"})));

    // Unnamed account addressed by its vendor label.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "accounts": [{
                "connectionId": "ca_2",
                "connector": "gmail",
                "status": "active",
                "label": "Personal",
                "active": true,
            }],
        }),
    );
    transport.push(
        409,
        json!({"error": {"code": "IDEMPOTENCY_CONFLICT", "message": "name already used"}}),
    );
    let client = portal(&transport);
    let out = client.rename("gmail", "Personal", "home").unwrap();
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("already used by another gmail account")
    );

    // No matching account is a tool error naming the existing accounts.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "accounts": [{
                "connectionId": "ca_3",
                "connector": "gmail",
                "status": "active",
                "label": "Personal",
                "alias": "home",
                "active": true,
            }],
        }),
    );
    let out = portal(&transport)
        .rename("gmail", "missing", "new")
        .unwrap();
    assert!(
        out["error"]
            .as_str()
            .unwrap()
            .contains("No gmail account is called 'missing'. Its accounts are: home.")
    );
}

#[test]
fn portal_reconnect_repairs_only_disconnected_and_force_uses_account_id() {
    // Non-force reconnect: gmail active -> no mint; notion disconnected -> mint with reinitiate.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "items": [
                {"connector": "gmail", "connected": true},
                {"connector": "notion", "connected": false},
            ],
        }),
    );
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "notion",
                "status": "initiated",
                "connectUrl": "https://connect.example/notion",
                "connectionId": "ca_notion",
                "statusReason": "finish in browser",
            }],
        }),
    );
    let client = portal(&transport);
    let rows = client
        .connections(
            &[
                HostedTarget {
                    name: "gmail".to_owned(),
                    alias: None,
                    to: None,
                },
                HostedTarget {
                    name: "notion".to_owned(),
                    alias: None,
                    to: None,
                },
            ],
            "reconnect",
            false,
        )
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["status"], "active");
    assert_eq!(rows[1]["status"], "initiated");
    assert_eq!(rows[1]["connection_id"], "ca_notion");
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(
        requests[1].body.as_ref().unwrap()["connectors"],
        json!(["notion"])
    );
    assert_eq!(requests[1].body.as_ref().unwrap()["reinitiate"], true);
    assert_eq!(
        requests[1].body.as_ref().unwrap()["initiator"],
        "agent_tool"
    );

    // Force reconnect of an aliased active account re-mints with its connection id and no alias.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "accounts": [{
                "connectionId": "ca_work",
                "connector": "gmail",
                "status": "active",
                "label": "work@example.com",
                "alias": "work",
                "active": true,
            }],
        }),
    );
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "gmail",
                "status": "active",
                "connectionId": "ca_new",
                "reinitiated": true,
            }],
        }),
    );
    let rows = portal(&transport)
        .connections(
            &[HostedTarget {
                name: "gmail".to_owned(),
                alias: Some("work".to_owned()),
                to: None,
            }],
            "reconnect",
            true,
        )
        .unwrap();
    assert_eq!(rows[0]["status"], "active");
    let requests = transport.requests();
    assert!(requests[0].url.ends_with("/api/v1/connectors/accounts"));
    assert_eq!(requests[1].body.as_ref().unwrap()["reinitiate"], true);
    assert_eq!(
        requests[1].body.as_ref().unwrap()["connectionId"],
        "ca_work"
    );
    assert!(requests[1].body.as_ref().unwrap().get("alias").is_none());

    // An unnamed account addressed by its label repairs by its connection id.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "accounts": [{
                "connectionId": "ca_personal",
                "connector": "gmail",
                "status": "inactive",
                "label": "Personal",
                "active": false,
            }],
        }),
    );
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "gmail",
                "status": "initiated",
                "connectUrl": "https://connect.example/gmail",
                "connectionId": "ca_personal",
            }],
        }),
    );
    let rows = portal(&transport)
        .connections(
            &[HostedTarget {
                name: "gmail".to_owned(),
                alias: Some("Personal".to_owned()),
                to: None,
            }],
            "reconnect",
            false,
        )
        .unwrap();
    assert_eq!(rows[0]["status"], "initiated");
    let requests = transport.requests();
    assert_eq!(
        requests[1].body.as_ref().unwrap()["connectionId"],
        "ca_personal"
    );
    assert!(requests[1].body.as_ref().unwrap().get("alias").is_none());
}

#[test]
fn portal_connect_marks_unknown_slug_with_closest_listed_name() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "granola",
                "status": "failed",
                "instruction": "This connector is not allowed by your organization's policy.",
            }],
        }),
    );
    transport.push(
        200,
        json!({
            "items": [
                {"connector": "gmail", "connected": false},
                {"connector": "granola_mcp", "connected": false},
            ],
        }),
    );
    let rows = portal(&transport)
        .connections(
            &[HostedTarget {
                name: "granola".to_owned(),
                alias: None,
                to: None,
            }],
            "connect",
            false,
        )
        .unwrap();
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(
        rows[0]["status_reason"],
        "'granola' is not a connector slug; use granola_mcp"
    );
    let requests = transport.requests();
    assert_eq!(requests[0].method, "POST");
    assert!(requests[0].url.ends_with("/v1/connectors/connections"));
    let body = requests[0].body.as_ref().unwrap();
    assert_eq!(body["connectors"], json!(["granola"]));
    assert_eq!(body["reinitiate"], false);
}

#[test]
fn connections_desktop_card_watcher_hides_urls_and_polls_accounts() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "gmail",
                "status": "initiated",
                "connectUrl": "https://connect.example/gmail",
                "connectionId": "ca_gmail",
            }],
        }),
    );
    transport.push(
        200,
        json!({"connectionId": "ca_gmail", "connector": "gmail", "status": "pending"}),
    );
    transport.push(
        200,
        json!({
            "connectionId": "ca_gmail",
            "connector": "gmail",
            "status": "active",
            "statusReason": "connected in browser",
        }),
    );
    let desktop = FakeCardDesktop::with_reply(Some(json!({})));
    let sleeps = Arc::new(Mutex::new(0usize));
    let sleeps_clone = Arc::clone(&sleeps);
    let tool = ConnectionsTool::new(Path::new("/tmp/no-profile"))
        .with_hosted(Arc::new(portal(&transport)))
        .with_backend(Arc::new(desktop.clone()))
        .with_watch(ConnectionWatch {
            attempts: 3,
            sleep: Arc::new(move |_| *sleeps_clone.lock().unwrap() += 1),
        });
    let out: Value =
        serde_json::from_str(&tool.invoke(&json!({"action": "connect", "connectors": ["gmail"]})))
            .unwrap();
    assert_eq!(out["settled_by"], "all_resolved");
    assert_eq!(out["status"], "settled");
    assert_eq!(out["targets"][0]["state"], "connected");
    assert_eq!(out["targets"][0]["detail"], "connected in browser");
    let serialized = out.to_string();
    assert!(!serialized.contains("connect_url"), "{serialized}");
    assert!(
        !serialized.contains("https://connect.example"),
        "{serialized}"
    );
    assert!(!serialized.contains("connection_id"), "{serialized}");
    assert_eq!(*sleeps.lock().unwrap(), 1);

    // The card payload carries the link and account id for the desktop panel.
    let card = desktop.last_card();
    assert_eq!(card["op_id"], out["op_id"]);
    assert_eq!(
        card["targets"][0]["connect_url"],
        "https://connect.example/gmail"
    );
    assert_eq!(card["targets"][0]["connection_id"], "ca_gmail");
    assert_eq!(card["targets"][0]["resolved"], false);
    assert!(card["targets"][0].get("display").is_none());
}

#[test]
fn connections_desktop_watcher_deadline_settles_not_connected_without_url() {
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "gmail",
                "status": "initiated",
                "connectUrl": "https://connect.example/gmail",
                "connectionId": "ca_gmail",
            }],
        }),
    );
    for _ in 0..2 {
        transport.push(
            200,
            json!({"connectionId": "ca_gmail", "connector": "gmail", "status": "pending"}),
        );
    }
    let desktop = FakeCardDesktop::with_reply(Some(json!({})));
    let tool = ConnectionsTool::new(Path::new("/tmp/no-profile"))
        .with_hosted(Arc::new(portal(&transport)))
        .with_backend(Arc::new(desktop))
        .with_watch(ConnectionWatch {
            attempts: 2,
            sleep: Arc::new(|_| {}),
        });
    let out: Value =
        serde_json::from_str(&tool.invoke(&json!({"action": "connect", "connectors": ["gmail"]})))
            .unwrap();
    assert_eq!(out["targets"][0]["state"], "not_connected");
    assert_eq!(out["settled_by"], "deadline");
    assert_eq!(out["timed_out"], true);
    assert!(!out.to_string().contains("connect_url"));
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);

    // A closed card without an answer also settles not_connected with no URL in the result.
    let transport = QueueTransport::default();
    transport.push(
        200,
        json!({
            "results": [{
                "connector": "gmail",
                "status": "initiated",
                "connectUrl": "https://connect.example/gmail",
                "connectionId": "ca_gmail",
            }],
        }),
    );
    let desktop = FakeCardDesktop::with_reply(None);
    let tool = ConnectionsTool::new(Path::new("/tmp/no-profile"))
        .with_hosted(Arc::new(portal(&transport)))
        .with_backend(Arc::new(desktop))
        .with_watch(ConnectionWatch {
            attempts: 2,
            sleep: Arc::new(|_| {}),
        });
    let out: Value =
        serde_json::from_str(&tool.invoke(&json!({"action": "connect", "connectors": ["gmail"]})))
            .unwrap();
    assert_eq!(out["targets"][0]["state"], "not_connected");
    assert_eq!(out["timed_out"], true);
    assert!(!out.to_string().contains("https://connect.example"));
}

#[test]
fn portal_client_profile_auth_reads_token_and_shared_root_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(
        root.join("auth.json"),
        json!({"providers": {"nous": {"access_token": "root-token"}}}).to_string(),
    )
    .unwrap();
    assert_eq!(nous_token(root).as_deref(), Some("root-token"));
    let child = root.join("profiles/work");
    std::fs::create_dir_all(&child).unwrap();
    assert_eq!(nous_token(&child).as_deref(), Some("root-token"));

    std::fs::write(
        child.join("auth.json"),
        json!({"providers": {"nous": {"auth_method": "anonymous", "connectors_token": {"access_token": "guest-token"}}}})
            .to_string(),
    )
    .unwrap();
    assert_eq!(nous_token(&child).as_deref(), Some("guest-token"));

    let client = PortalHostedConnectors::from_profile(&child);
    assert!(client.available());
}

fn facts() -> Facts {
    Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        plugins: vec!["blender".to_owned()],
        locale: Some("en".to_owned()),
        ..Facts::default()
    }
}

#[test]
fn setup_beat_observe_tool_result_settles_beats_and_appends_reminder() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    setup_beat::start_onboarding(profile, "s1", facts()).unwrap();
    let tool = SetupBeatTool::new(profile).with_session_id(Some("s1".to_owned()));
    let name = tool.invoke(&json!({"beat": "name", "value": "Ada"}));
    assert!(name.contains("recorded"), "{name}");

    let theme_result = json!({
        "ok": true,
        "applied": {"accent": "violet", "mode": "dark", "layout": "terminal-deck"},
    })
    .to_string();
    let observed =
        setup_beat::observe_tool_result(profile, "s1", "set_theme", &json!({}), &theme_result);
    let parsed: Value = serde_json::from_str(&observed).unwrap();
    assert_eq!(parsed["ok"], true);
    assert!(
        parsed["reminder"]
            .as_str()
            .unwrap()
            .contains("Layout Elite is on")
    );
    let record = setup_beat::load_record(profile, "s1").unwrap();
    assert_eq!(record.beats["theme"], "done");
    assert_eq!(record.beats["layout"], "done");
    assert_eq!(record.picks.accent.as_deref(), Some("violet"));
    assert_eq!(record.picks.mode.as_deref(), Some("dark"));
    assert_eq!(record.picks.layout.as_deref(), Some("terminal-deck"));

    // Re-applying a settled theme/layout asks the model not to apply it again.
    let repeat =
        setup_beat::observe_tool_result(profile, "s1", "set_theme", &json!({}), &theme_result);
    let repeat: Value = serde_json::from_str(&repeat).unwrap();
    assert!(
        repeat["reminder"]
            .as_str()
            .unwrap()
            .contains("The layout was already set")
    );

    let display_result = json!({
        "connected": ["slack"],
        "newly_connected": ["slack"],
    })
    .to_string();
    let observed = setup_beat::observe_tool_result(
        profile,
        "s1",
        "manage_connections",
        &json!({"action": "display"}),
        &display_result,
    );
    let parsed: Value = serde_json::from_str(&observed).unwrap();
    assert!(
        parsed["reminder"]
            .as_str()
            .unwrap()
            .contains("Connected: slack")
    );
    let record = setup_beat::load_record(profile, "s1").unwrap();
    assert_eq!(record.beats["connectors"], "done");
    assert_eq!(record.picks.connected, ["slack"]);

    let tour_result = json!({"success": true}).to_string();
    let observed = setup_beat::observe_tool_result(
        profile,
        "s1",
        "gui_tour",
        &json!({"action": "start", "preset": "quick"}),
        &tour_result,
    );
    let parsed: Value = serde_json::from_str(&observed).unwrap();
    assert!(
        parsed["reminder"]
            .as_str()
            .unwrap()
            .contains("The tour is already running")
    );
    let record = setup_beat::load_record(profile, "s1").unwrap();
    assert_eq!(record.beats["tour"], "done");
    assert_eq!(record.picks.tour.as_deref(), Some("quick"));

    // A tool that cannot settle a beat passes the result through untouched.
    let plain = "{\"ok\":true}";
    assert_eq!(
        setup_beat::observe_tool_result(profile, "s1", "set_theme", &json!({}), plain),
        plain
    );
    // A non-JSON result also passes through.
    let raw = "not json";
    assert_eq!(
        setup_beat::observe_tool_result(profile, "s1", "set_theme", &json!({}), raw),
        raw
    );
}

#[tokio::test]
async fn dispatcher_observe_hook_settles_theme_for_onboarding_chat() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let facts = facts();
    setup_beat::start_onboarding(profile, "chat-1", facts).unwrap();
    // Move to the theme beat.
    let setup = SetupBeatTool::new(profile).with_session_id(Some("chat-1".to_owned()));
    let _ = setup.invoke(&json!({"beat": "name", "value": "Ada"}));
    let desktop = FakeCardDesktop::with_reply(Some(json!({"answer": {"layout": "sidebar-left"}})));
    let mut tools = Tools::new(
        false,
        &[Toolset::ONBOARDING, Toolset::DESKTOP_UI],
        None,
        profile,
    )
    .with_desktop_backend(Arc::new(desktop));
    let session = hermes_contracts::SessionId::try_from("chat-1".to_owned()).unwrap();
    tools.scope_process_registry(&session);
    let call = hermes_contracts::ToolCall {
        id: "c1".to_owned(),
        name: "set_theme".to_owned(),
        arguments: json!({"accent": "violet"}),
    };
    let result = tools.invoke(&call, &[]).await.unwrap();
    let parsed: Value = serde_json::from_str(&result).unwrap();
    assert!(parsed.get("error").is_none(), "{result}");
    assert!(
        parsed
            .get("reminder")
            .and_then(Value::as_str)
            .is_some_and(|reminder| reminder.contains("Accent violet is on")),
        "{result}"
    );
    let record = setup_beat::load_record(profile, "chat-1").unwrap();
    assert_eq!(record.beats["theme"], "done");
    assert_eq!(record.picks.accent.as_deref(), Some("violet"));
}

#[test]
fn setup_beat_localized_name_question_and_first_task_guidance() {
    assert_eq!(
        setup_beat::question("name", Some("de-DE")),
        "Wie darf ich Sie nennen?"
    );
    assert_eq!(
        setup_beat::question("name", Some("zh_TW")),
        "我該怎麼稱呼你？"
    );
    assert_eq!(
        setup_beat::question("name", Some("zh-CN")),
        "我该怎么称呼你？"
    );
    assert_eq!(
        setup_beat::question("name", Some("fr")),
        "Comment dois-je vous appeler ?"
    );
    assert_eq!(
        setup_beat::question("name", None),
        "What should I call you?"
    );
    assert_eq!(setup_beat::question("theme", Some("de")), "Pick a colour.");

    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let mut facts = facts();
    facts.locale = Some("de-DE".to_owned());
    setup_beat::start_onboarding(profile, "s-de", facts).unwrap();
    let desktop = FakeCardDesktop::with_reply(Some(json!({"said": "Ada"})));
    let tool = SetupBeatTool::new(profile)
        .with_backend(Arc::new(desktop.clone()))
        .with_session_id(Some("s-de".to_owned()));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({"beat": "next"}))).unwrap();
    assert_eq!(out["answer"], json!({"name": "Ada"}));
    assert_eq!(desktop.last_card()["question"], "Wie darf ich Sie nennen?");

    // Skip to the build beat and check the full guidance body lands in the reminder.
    for beat in ["theme", "layout", "connectors", "plugins", "tour"] {
        let _ = tool.invoke(&json!({"beat": beat, "skip": true}));
    }
    let card = FakeCardDesktop::with_reply(Some(json!({"answer": {"build": "explain"}})));
    let tool = SetupBeatTool::new(profile)
        .with_backend(Arc::new(card))
        .with_session_id(Some("s-de".to_owned()));
    let out: Value = serde_json::from_str(&tool.invoke(&json!({
        "beat": "build",
        "options": [{"id": "explain", "label": "Explain gravity"}],
    })))
    .unwrap();
    assert_eq!(out["completed"], true);
    let reminder = out["reminder"].as_str().unwrap();
    assert!(
        reminder.contains("Load these skills with skill_view first:"),
        "{reminder}"
    );
    assert!(reminder.contains("grounded-citations"), "{reminder}");
    assert!(reminder.contains("When you make a page"), "{reminder}");
    assert!(reminder.contains("How to work"), "{reminder}");
    assert!(
        reminder.contains("This Mac: check with `which brew`"),
        "{reminder}"
    );
    assert!(reminder.contains("setup_beat(beat=\"done\")"), "{reminder}");
}

#[test]
fn setup_beat_install_flag_writes_and_sessionless_retirement() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    std::fs::write(
        profile.join("config.yaml"),
        "# keep this comment\nonboarding:\n  run: true\n",
    )
    .unwrap();
    setup_beat::start_onboarding(profile, "s1", facts()).unwrap();
    setup_beat::start_onboarding(profile, "s2", facts()).unwrap();
    let first = setup_beat::end_onboarding(profile, "s1").unwrap();
    assert_eq!(first.phase, "skipped");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
    assert!(!config.contains("profile_build_offered"), "{config}");

    // Retiring conversational runs marks them sessionless and leaves the install flag alone.
    let retired = setup_beat::retire_conversational_runs(profile);
    assert_eq!(retired, vec!["s2".to_owned()]);
    let second = setup_beat::load_record(profile, "s2").unwrap();
    assert_eq!(second.sessionless, Some(true));
    assert_eq!(second.phase, "skipped");
    assert_eq!(second.ended_by.as_deref(), Some("replaced"));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
    assert!(!config.contains("profile_build_offered"), "{config}");

    // A sessionless record does not write the flag on end/save.
    let restarted = setup_beat::start_onboarding(profile, "s3", facts()).unwrap();
    assert!(restarted.is_active());
    let ended = setup_beat::end_onboarding(profile, "s3").unwrap();
    assert_eq!(ended.phase, "skipped");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("# keep this comment"), "{config}");
    assert!(config.contains("run: false"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");

    // start_onboarding marks an unset config mid-onboarding.
    let fresh = tempfile::tempdir().unwrap();
    setup_beat::start_onboarding(fresh.path(), "s4", facts()).unwrap();
    let config = std::fs::read_to_string(fresh.path().join("config.yaml")).unwrap();
    assert!(config.contains("run: true"), "{config}");
}

#[test]
fn platform_defaults_inject_x_search_and_connections_for_implicit_bundles() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    std::fs::write(
        profile.join(".env"),
        "XAI_API_KEY=xai-test-key\nTOOL_GATEWAY_USER_TOKEN=nous-test-token\n",
    )
    .unwrap();
    let defaults = platform_default_toolsets_for_profile(Some(profile), "", "cli").unwrap();
    assert!(defaults.contains(&Toolset::X_SEARCH), "{defaults:?}");
    assert!(defaults.contains(&Toolset::CONNECTIONS), "{defaults:?}");

    let composite = platform_default_toolsets_for_profile(
        Some(profile),
        "platform_toolsets:\n  cli: [hermes-cli]\n",
        "cli",
    )
    .unwrap();
    assert!(composite.contains(&Toolset::X_SEARCH), "{composite:?}");
    assert!(composite.contains(&Toolset::CONNECTIONS), "{composite:?}");

    let explicit = platform_default_toolsets_for_profile(
        Some(profile),
        "platform_toolsets:\n  cli: [todo]\n",
        "cli",
    )
    .unwrap();
    assert_eq!(explicit, [Toolset::TODO]);
    let empty = platform_default_toolsets_for_profile(
        Some(profile),
        "platform_toolsets:\n  cli: []\n",
        "cli",
    )
    .unwrap();
    assert!(empty.is_empty());

    // `tools.connectors.enabled: false` withdraws the connector default.
    std::fs::write(
        profile.join("config.yaml"),
        "tools:\n  connectors:\n    enabled: false\n",
    )
    .unwrap();
    let disabled = platform_default_toolsets_for_profile(Some(profile), "", "cli").unwrap();
    assert!(disabled.contains(&Toolset::X_SEARCH));
    assert!(!disabled.contains(&Toolset::CONNECTIONS));

    // No xAI credentials, no x_search; explicit opt-in still works.
    let empty_profile = tempfile::tempdir().unwrap();
    let plain =
        platform_default_toolsets_for_profile(Some(empty_profile.path()), "", "cli").unwrap();
    assert!(!plain.contains(&Toolset::X_SEARCH));
    assert!(!plain.contains(&Toolset::CONNECTIONS));
    let explicit_xsearch = platform_default_toolsets_for_profile(
        Some(empty_profile.path()),
        "platform_toolsets:\n  cli: [x_search]\n",
        "cli",
    )
    .unwrap();
    assert_eq!(explicit_xsearch, [Toolset::X_SEARCH]);
}

#[test]
fn session_platform_folding_and_onboarding_helpers_are_deterministic() {
    assert_eq!(
        session_platform_tool_drops(Some("desktop")),
        Vec::<&str>::new()
    );
    assert_eq!(
        session_platform_tool_drops(Some("tui")),
        ["manage_catalog", "setup_beat"]
    );
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::from_entries(Vec::new());
    let desktop = apply_session_toolset_folds(vec!["web".to_owned()], "desktop", &disabled, false);
    assert_eq!(desktop, ["web", "catalog", "desktop_ui", "project"]);
    let tui = apply_session_toolset_folds(vec!["web".to_owned()], "tui", &disabled, false);
    assert_eq!(tui, ["web", "project"]);
    let cli = apply_session_toolset_folds(
        vec![
            "web".to_owned(),
            "catalog".to_owned(),
            "onboarding".to_owned(),
        ],
        "cli",
        &disabled,
        false,
    );
    assert_eq!(cli, ["web"]);
    assert_eq!(
        onboarding_chat_toolsets(Some(vec!["web".to_owned()]), true),
        Some(vec!["web".to_owned(), "onboarding".to_owned()])
    );
    assert_eq!(
        onboarding_chat_toolsets(Some(vec!["web".to_owned()]), false),
        Some(vec!["web".to_owned()])
    );
    assert_eq!(
        onboarding_chat_toolsets(Some(Vec::new()), true),
        Some(Vec::new())
    );
}
