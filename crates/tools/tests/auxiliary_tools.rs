#![forbid(unsafe_code)]
//! Integration tests for the auxiliary model-facing tools: desktop GUI affordances, desktop
//! projects, catalog management, connection management and onboarding cards.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hermes_config::document as doc;
use hermes_contracts::{SessionId, ToolCall};
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::connections::{HostedConnectors, HostedTarget};
use hermes_tools::desktop_host::DesktopHost;
use hermes_tools::desktop_ui::{DesktopBackend, WorkspaceMove};
use hermes_tools::registry::{self, ApprovalPolicy, EffectClass, Toolset};
use hermes_tools::setup_beat::{self, Facts, SetupBeatTool};
use serde_json::{Value, json};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    profile: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        Self {
            _temp: temp,
            profile,
        }
    }

    fn config(&self, text: &str) {
        std::fs::write(self.profile.join("config.yaml"), text).unwrap();
    }

    fn env(&self, name: &str, value: &str) {
        let path = self.profile.join(".env");
        let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
        existing.push_str(&format!("{name}={value}\n"));
        std::fs::write(path, existing).unwrap();
    }
}

#[derive(Clone)]
struct FakeDesktop {
    available: bool,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    acts: Arc<Mutex<Vec<Value>>>,
    replies: Arc<Mutex<HashMap<String, VecDeque<Option<Value>>>>>,
    act_reply: Arc<Mutex<Value>>,
    preview_replies: Arc<Mutex<VecDeque<Value>>>,
    card_replies: Arc<Mutex<VecDeque<Option<Value>>>>,
    move_reply: Arc<Mutex<WorkspaceMove>>,
}

impl Default for FakeDesktop {
    fn default() -> Self {
        Self {
            available: false,
            events: Arc::default(),
            requests: Arc::default(),
            acts: Arc::default(),
            replies: Arc::default(),
            act_reply: Arc::new(Mutex::new(json!({"success": true}))),
            preview_replies: Arc::default(),
            card_replies: Arc::default(),
            move_reply: Arc::new(Mutex::new(WorkspaceMove::NotMoved(
                "no live GUI session to move (CLI/messaging): only the active project changed"
                    .to_owned(),
            ))),
        }
    }
}

impl FakeDesktop {
    fn available() -> Self {
        Self {
            available: true,
            move_reply: Arc::new(Mutex::new(WorkspaceMove::Moved)),
            ..Self::default()
        }
    }

    fn push_reply(&self, method: &str, reply: Option<Value>) {
        self.replies
            .lock()
            .unwrap()
            .entry(method.to_owned())
            .or_default()
            .push_back(reply);
    }

    fn push_act(&self, reply: Value) {
        self.preview_replies.lock().unwrap().push_back(reply);
    }

    fn push_card(&self, reply: Option<Value>) {
        self.card_replies.lock().unwrap().push_back(reply);
    }

    fn last_event(&self) -> (String, Value) {
        self.events.lock().unwrap().last().cloned().unwrap()
    }

    fn last_request(&self) -> (String, Value) {
        self.requests.lock().unwrap().last().cloned().unwrap()
    }
}

impl DesktopBackend for FakeDesktop {
    fn available(&self) -> bool {
        self.available
    }

    fn request(&self, method: &str, payload: Value) -> Result<Option<Value>, String> {
        self.requests
            .lock()
            .unwrap()
            .push((method.to_owned(), payload));
        if let Some(reply) = self
            .replies
            .lock()
            .unwrap()
            .get_mut(method)
            .and_then(VecDeque::pop_front)
        {
            return Ok(reply);
        }
        Ok(Some(json!({"success": true})))
    }

    fn emit(&self, event: &str, payload: Value) -> Result<bool, String> {
        self.events
            .lock()
            .unwrap()
            .push((event.to_owned(), payload));
        Ok(self.available)
    }

    fn preview_act(&self, payload: Value) -> Result<Value, String> {
        self.acts.lock().unwrap().push(payload);
        Ok(self
            .preview_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.act_reply.lock().unwrap().clone()))
    }

    fn read_preview(&self, start: Option<i64>, count: Option<i64>) -> Result<Value, String> {
        self.requests.lock().unwrap().push((
            "preview.read".to_owned(),
            json!({"start": start, "count": count}),
        ));
        Ok(self
            .preview_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Value::Null))
    }

    fn read_window_below(&self) -> Result<Value, String> {
        self.requests
            .lock()
            .unwrap()
            .push(("window.read".to_owned(), Value::Null));
        if let Some(reply) = self
            .replies
            .lock()
            .unwrap()
            .get_mut("window.read")
            .and_then(VecDeque::pop_front)
        {
            return Ok(reply.unwrap_or(Value::Null));
        }
        Ok(Value::Null)
    }

    fn connection_card(&self, payload: Value) -> Result<Option<Value>, String> {
        self.requests
            .lock()
            .unwrap()
            .push(("connection.card".to_owned(), payload));
        Ok(self.card_replies.lock().unwrap().pop_front().flatten())
    }

    fn move_workspace(
        &self,
        task_id: &str,
        path: &str,
        name: &str,
    ) -> Result<WorkspaceMove, String> {
        self.requests.lock().unwrap().push((
            "move_workspace".to_owned(),
            json!({"task_id": task_id, "path": path, "name": name}),
        ));
        Ok(self.move_reply.lock().unwrap().clone())
    }
}

#[derive(Clone, Default)]
struct FakeHosted {
    available: bool,
    connectors: Arc<Mutex<Vec<Value>>>,
    connect_rows: Arc<Mutex<Vec<Value>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl HostedConnectors for FakeHosted {
    fn available(&self) -> bool {
        self.available
    }

    fn list_connectors(&self) -> Result<Vec<Value>, String> {
        self.calls.lock().unwrap().push("list".to_owned());
        Ok(self.connectors.lock().unwrap().clone())
    }

    fn connections(
        &self,
        targets: &[HostedTarget],
        action: &str,
        force: bool,
    ) -> Result<Vec<Value>, String> {
        self.calls.lock().unwrap().push(format!(
            "connections:{action}:{force}:{}",
            targets
                .iter()
                .map(|target| target.name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        ));
        Ok(self.connect_rows.lock().unwrap().clone())
    }

    fn rename(&self, connector: &str, alias: &str, to: &str) -> Result<Value, String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("rename:{connector}:{alias}:{to}"));
        Ok(json!({"renamed": {"connector": connector, "alias": to, "label": to}}))
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

async fn invoke(tools: &Tools, name: &str, arguments: Value) -> Value {
    let raw = tools
        .invoke(&call("c", name, arguments), &[])
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

fn deserialize(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|error| panic!("bad JSON {raw}: {error}"))
}

#[test]
fn registry_wires_all_auxiliary_tools_into_toolsets_effects_and_approvals() {
    for (name, toolset, effect, approval) in [
        (
            "x_search",
            "x_search",
            EffectClass::ReadOnly,
            ApprovalPolicy::Auto,
        ),
        (
            "read_terminal",
            "desktop_ui",
            EffectClass::ReadOnly,
            ApprovalPolicy::Auto,
        ),
        (
            "close_terminal",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "desktop_preview",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "drive_preview",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "annotate_preview",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "focus_pane",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "gui_tour",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "set_theme",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "show_tip",
            "desktop_ui",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "read_window_below",
            "desktop_ui",
            EffectClass::ReadOnly,
            ApprovalPolicy::Auto,
        ),
        (
            "desktop_project",
            "project",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "manage_catalog",
            "catalog",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "manage_connections",
            "connections",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
        (
            "setup_beat",
            "onboarding",
            EffectClass::External,
            ApprovalPolicy::SelfChecked,
        ),
    ] {
        let metadata = registry::metadata(name).unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(metadata.toolset, Some(toolset), "{name}");
        assert_eq!(metadata.effect, effect, "{name}");
        assert_eq!(metadata.approval, approval, "{name}");
        assert_eq!(
            metadata.read_only,
            effect == EffectClass::ReadOnly,
            "{name}"
        );
        assert!(
            registry::toolset_names().any(|candidate| candidate == toolset),
            "missing toolset {toolset}"
        );
        assert!(Toolset::from_name(toolset).is_some());
    }
}

#[tokio::test]
async fn explicit_toolsets_prepare_effects_and_approval_gates() {
    let fixture = Fixture::new();
    fixture.config(
        "platform_toolsets:\n  cli: [x_search, desktop_ui, project, catalog, connections, onboarding]\n",
    );
    let source = std::fs::read_to_string(fixture.profile.join("config.yaml")).unwrap();
    let selected = hermes_tools::dispatcher::platform_default_toolsets(&source, "cli").unwrap();
    for toolset in [
        Toolset::X_SEARCH,
        Toolset::DESKTOP_UI,
        Toolset::PROJECT,
        Toolset::CATALOG,
        Toolset::CONNECTIONS,
        Toolset::ONBOARDING,
    ] {
        assert!(selected.contains(&toolset), "missing {:?}", toolset.name());
    }
    let defaults = hermes_tools::dispatcher::platform_default_toolsets("", "cli").unwrap();
    assert!(!defaults.contains(&Toolset::X_SEARCH));
    assert!(!defaults.contains(&Toolset::DESKTOP_UI));

    // `tools.connectors.enabled: false` withdraws manage_connections from the schema.
    fixture.config("tools:\n  connectors:\n    enabled: false\n");
    let gated = Tools::new(false, &[Toolset::CONNECTIONS], None, &fixture.profile);
    assert!(!gated.has_tool("manage_connections"));
    fixture.config("");

    fixture.env("XAI_API_KEY", "xai-test-key");
    let tools = Tools::new(
        false,
        &[
            Toolset::X_SEARCH,
            Toolset::DESKTOP_UI,
            Toolset::PROJECT,
            Toolset::CATALOG,
            Toolset::CONNECTIONS,
            Toolset::ONBOARDING,
        ],
        None,
        &fixture.profile,
    )
    .with_desktop_backend(Arc::new(FakeDesktop::available()));
    let session = SessionId::try_from("s".to_owned()).unwrap();
    // (tool, arguments, expected effect, expected approval for external calls)
    for (name, arguments, expected, approved) in [
        (
            "x_search",
            json!({"query": "x"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "drive_preview",
            json!({"action": "elements"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "drive_preview",
            json!({"action": "click", "ref": "@e1"}),
            ToolEffect::External,
            true,
        ),
        (
            "desktop_preview",
            json!({"action": "read"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "desktop_preview",
            json!({"action": "open", "url": "https://x.example"}),
            ToolEffect::External,
            true,
        ),
        ("read_window_below", json!({}), ToolEffect::ReplaySafe, true),
        (
            "set_theme",
            json!({"accent": "violet"}),
            ToolEffect::External,
            true,
        ),
        (
            "desktop_project",
            json!({"action": "list"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "desktop_project",
            json!({"action": "create", "name": "x"}),
            ToolEffect::External,
            true,
        ),
        (
            "manage_catalog",
            json!({"action": "search"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "manage_catalog",
            json!({"action": "install", "items": [{"kind": "plugin", "id": "x"}]}),
            ToolEffect::External,
            true,
        ),
        (
            "manage_connections",
            json!({"action": "status"}),
            ToolEffect::ReplaySafe,
            true,
        ),
        (
            "manage_connections",
            json!({"action": "enable", "connectors": [{"name": "x", "mcp": true}]}),
            ToolEffect::External,
            true,
        ),
        (
            "setup_beat",
            json!({"beat": "next"}),
            ToolEffect::External,
            true,
        ),
    ] {
        let tool_call = call("c", name, arguments);
        match tools.prepare(&tool_call).unwrap() {
            ToolPreparation::Ready(effect) => {
                assert_eq!(
                    matches!(effect, ToolEffect::ReplaySafe),
                    matches!(expected, ToolEffect::ReplaySafe),
                    "{name}: effect class mismatch"
                );
            }
            ToolPreparation::Blocked(reason) => panic!("{name} blocked: {reason}"),
        }
        if approved && matches!(expected, ToolEffect::External) {
            assert!(
                matches!(
                    tools.approve_external(&session, &tool_call).await,
                    ApprovalDecision::Approved
                ),
                "{name} should be self-checked approved"
            );
        }
    }
}

#[tokio::test]
async fn desktop_tools_fail_closed_without_a_backend_and_respect_display_switches() {
    let fixture = Fixture::new();
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile);
    for name in [
        "read_terminal",
        "close_terminal",
        "desktop_preview",
        "drive_preview",
        "annotate_preview",
        "focus_pane",
        "gui_tour",
        "read_window_below",
        "set_theme",
        "show_tip",
    ] {
        assert!(tools.has_tool(name), "missing {name}");
    }
    for (name, arguments, needle) in [
        (
            "read_terminal",
            json!({"start_line": 0, "count": 5}),
            "read_terminal is only available",
        ),
        (
            "close_terminal",
            json!({"process_id": "proc-1"}),
            "close_terminal is only available",
        ),
        (
            "desktop_preview",
            json!({"action": "open", "url": "https://example.com"}),
            "desktop app",
        ),
        (
            "desktop_preview",
            json!({"action": "read"}),
            "read_preview is only available",
        ),
        (
            "drive_preview",
            json!({"action": "elements"}),
            "desktop app",
        ),
        (
            "annotate_preview",
            json!({"action": "add", "ref": "@e1"}),
            "desktop app",
        ),
        (
            "focus_pane",
            json!({"pane": "chat"}),
            "Pane focus is only available",
        ),
        ("gui_tour", json!({"action": "targets"}), "desktop app"),
        ("read_window_below", json!({}), "desktop app"),
        ("set_theme", json!({"accent": "violet"}), "desktop app"),
        (
            "show_tip",
            json!({"text": "Hi", "selector": "#a"}),
            "tip is only available",
        ),
    ] {
        let result = invoke(&tools, name, arguments).await;
        let error = result["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {result}"));
        assert!(error.contains(needle), "{name}: {error}");
    }

    // `display.in_app_tours` / `in_app_tips` withdraw the tools from the schema.
    fixture.config("display:\n  in_app_tours: false\n  in_app_tips: false\n");
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile);
    assert!(!tools.has_tool("gui_tour"));
    assert!(!tools.has_tool("show_tip"));
    assert!(tools.has_tool("set_theme"));
}

#[tokio::test]
async fn read_terminal_and_close_terminal_round_trip_through_desktop_host() {
    let fixture = Fixture::new();
    let host = DesktopHost::new();
    host.attach();
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile)
        .with_desktop_backend(host.backend());
    let responder = {
        let host = host.clone();
        thread::spawn(move || {
            let request = host
                .wait_for_request(Duration::from_secs(2))
                .expect("terminal.read request");
            assert_eq!(request.method, "terminal.read");
            assert_eq!(request.payload, json!({"start": 2, "count": 3}));
            assert!(host.answer(
                &request.id,
                Value::String(
                    json!({"total_lines": 9, "start": 2, "end": 5, "text": "line two"}).to_string()
                )
            ));
        })
    };
    let read = invoke(
        &tools,
        "read_terminal",
        json!({"start_line": "2", "count": 3}),
    )
    .await;
    assert_eq!(read["total_lines"], 9);
    assert_eq!(read["text"], "line two");
    responder.join().unwrap();

    let invalid = invoke(&tools, "read_terminal", json!({"start_line": "lots"})).await;
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("must be integers"),
        "{invalid}"
    );
    let empty_host = DesktopHost::new();
    empty_host.attach();
    let empty_tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile)
        .with_desktop_backend(empty_host.backend());
    let empty_responder = {
        let host = empty_host.clone();
        thread::spawn(move || {
            let request = host
                .wait_for_request(Duration::from_secs(2))
                .expect("empty terminal.read request");
            assert!(host.answer(&request.id, Value::String(String::new())));
        })
    };
    let empty = invoke(&empty_tools, "read_terminal", json!({})).await;
    assert!(
        empty["error"]
            .as_str()
            .unwrap()
            .contains("No in-app terminal answered"),
        "{empty}"
    );
    empty_responder.join().unwrap();

    let closed = invoke(&tools, "close_terminal", json!({"process_id": "proc-42"})).await;
    assert_eq!(closed["status"], "ok", "{closed}");
    assert_eq!(closed["closed"], "proc-42");
    assert!(closed["note"].as_str().unwrap().contains("not killed"));
    assert_eq!(
        host.take_event(),
        Some(hermes_tools::desktop_host::HostEvent {
            event: "terminal.close".to_owned(),
            payload: json!({"process_id": "proc-42"})
        })
    );
    let missing = invoke(&tools, "close_terminal", json!({"process_id": "  "})).await;
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("process_id is required"),
        "{missing}"
    );
    let off_desktop = invoke(
        &Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile),
        "close_terminal",
        json!({"process_id": "proc-42"}),
    )
    .await;
    assert_eq!(off_desktop["status"], "error");
    assert!(
        off_desktop["error"]
            .as_str()
            .unwrap()
            .contains("close_terminal is only available")
    );
}

#[tokio::test]
async fn desktop_preview_open_close_read_and_directory_guard() {
    let fixture = Fixture::new();
    let fake = FakeDesktop::available();
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile)
        .with_desktop_backend(Arc::new(fake.clone()));

    let opened = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "open", "url": "`www.cnn.com`", "label": " site "}),
    )
    .await;
    assert_eq!(
        opened,
        json!({"success": true, "url": "https://www.cnn.com", "label": "site"})
    );
    assert_eq!(
        fake.last_event(),
        (
            "preview.open".to_owned(),
            json!({"url": "https://www.cnn.com", "label": "site"})
        )
    );

    let closed = invoke(&tools, "desktop_preview", json!({"action": "close"})).await;
    assert_eq!(closed, json!({"success": true, "closed": "all"}));
    assert_eq!(
        fake.last_event(),
        ("preview.close".to_owned(), json!({"url": ""}))
    );
    let closed_domain = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "close", "url": "www.cnn.com"}),
    )
    .await;
    assert_eq!(closed_domain["closed"], "https://www.cnn.com");

    let directory = fixture.profile.join("folder");
    std::fs::create_dir_all(&directory).unwrap();
    let before = fake.events.lock().unwrap().len();
    let refused = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "open", "url": directory.to_string_lossy()}),
    )
    .await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("directories are not previewable")
    );
    assert_eq!(fake.events.lock().unwrap().len(), before);
    let path_text = directory
        .to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "%20");
    let file_uri = if path_text.starts_with('/') {
        format!("file://{path_text}")
    } else {
        format!("file:///{path_text}")
    };
    let refused = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "open", "url": file_uri}),
    )
    .await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("directories are not previewable")
    );

    fake.push_act(json!({"kind": "url", "url": "https://example.com", "text": "hello"}));
    let read = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "read", "start": -5, "count": 0}),
    )
    .await;
    assert_eq!(
        read,
        json!({"kind": "url", "url": "https://example.com", "text": "hello"})
    );
    let (method, payload) = fake.last_request();
    assert_eq!(method, "preview.read");
    assert_eq!(payload, json!({"start": 0, "count": 1}));

    let invalid = invoke(
        &tools,
        "desktop_preview",
        json!({"action": "read", "start": "lots"}),
    )
    .await;
    assert!(invalid["error"].as_str().unwrap().contains("integers"));
    let empty = invoke(&tools, "desktop_preview", json!({"action": "read"})).await;
    assert!(
        empty["error"]
            .as_str()
            .unwrap()
            .contains("call open_preview first")
    );
    let unknown = invoke(&tools, "desktop_preview", json!({"action": "teleport"})).await;
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("action must be one of")
    );
}

#[tokio::test]
async fn drive_preview_and_annotate_preview_validate_and_forward_payloads() {
    let fixture = Fixture::new();
    let fake = FakeDesktop::available();
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile)
        .with_desktop_backend(Arc::new(fake.clone()));

    fake.push_act(json!({"success": true, "elements": [{"ref": "@e1"}]}));
    let elements = invoke(&tools, "drive_preview", json!({"action": "elements"})).await;
    assert_eq!(elements["elements"][0]["ref"], "@e1");
    assert_eq!(
        fake.acts.lock().unwrap().last().unwrap(),
        &json!({"action": "elements"})
    );

    fake.push_act(json!({"success": true}));
    let typed = invoke(
        &tools,
        "drive_preview",
        json!({"action": "type", "ref": "inp-password", "text": "", "submit": true}),
    )
    .await;
    assert_eq!(typed["success"], true);
    assert_eq!(
        fake.acts.lock().unwrap().last().unwrap(),
        &json!({"action": "type", "ref": "inp-password", "text": "", "submit": true})
    );

    for (arguments, needle) in [
        (json!({"action": "teleport"}), "action must be one of"),
        (json!({"action": "click"}), "needs a ref"),
        (
            json!({"action": "type", "ref": "@e1"}),
            "type needs the text",
        ),
        (
            json!({"action": "press", "ref": "@e1"}),
            "press needs a key",
        ),
        (
            json!({"action": "scroll", "to": "sideways"}),
            "to must be one of",
        ),
        (json!({"action": "scroll", "amount": "lots"}), "integers"),
    ] {
        let result = invoke(&tools, "drive_preview", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{result}"
        );
    }
    fake.push_act(Value::String(String::new()));
    let empty = invoke(&tools, "drive_preview", json!({"action": "elements"})).await;
    let error = empty["error"].as_str().unwrap();
    assert!(error.contains("no preview tab is open"));
    assert!(error.contains("older than this backend"));

    fake.push_act(json!({"success": true, "acted": "pinned"}));
    let added = invoke(
        &tools,
        "annotate_preview",
        json!({"action": "add", "ref": "@e4", "label": "cheapest"}),
    )
    .await;
    assert_eq!(added["acted"], "pinned");
    assert_eq!(
        fake.acts.lock().unwrap().last().unwrap(),
        &json!({"action": "pin", "ref": "@e4", "text": "cheapest"})
    );
    fake.push_act(json!({"success": true}));
    let cleared = invoke(
        &tools,
        "annotate_preview",
        json!({"action": "clear", "ref": "@e4", "selector": "a"}),
    )
    .await;
    assert_eq!(cleared["success"], true);
    assert_eq!(
        fake.acts.lock().unwrap().last().unwrap(),
        &json!({"action": "unpin"})
    );
    let missing = invoke(&tools, "annotate_preview", json!({"action": "remove"})).await;
    assert!(missing["error"].as_str().unwrap().contains("needs a ref"));
    fake.push_act(json!({"success": true}));
    let defaulted = invoke(&tools, "annotate_preview", json!({"ref": "@e2"})).await;
    assert_eq!(defaulted["success"], true);
    assert_eq!(fake.acts.lock().unwrap().last().unwrap()["action"], "pin");
}

#[tokio::test]
async fn gui_tour_tip_theme_focus_and_window_tools_round_trip() {
    let fixture = Fixture::new();
    let fake = FakeDesktop::available();
    let tools = Tools::new(false, &[Toolset::DESKTOP_UI], None, &fixture.profile)
        .with_desktop_backend(Arc::new(fake.clone()));

    let focus = invoke(&tools, "focus_pane", json!({"pane": "  CHAT "})).await;
    assert_eq!(focus, json!({"success": true, "pane": "chat"}));
    assert_eq!(
        fake.last_event(),
        ("pane.reveal".to_owned(), json!({"pane": "chat"}))
    );
    let bad_pane = invoke(&tools, "focus_pane", json!({"pane": "kitchen"})).await;
    assert!(
        bad_pane["error"]
            .as_str()
            .unwrap()
            .contains("pane must be one of")
    );

    fake.push_reply(
        "tour",
        Some(json!({"success": true, "matched": true, "step": 2})),
    );
    let tour = invoke(
        &tools,
        "gui_tour",
        json!({"action": "show", "selector": "#composer", "title": "Composer"}),
    )
    .await;
    assert_eq!(tour, json!({"success": true, "matched": true, "step": 2}));
    let (method, payload) = fake.last_request();
    assert_eq!(method, "tour");
    assert_eq!(
        payload,
        json!({"action": "show", "surface": "app", "selector": "#composer", "title": "Composer"})
    );
    fake.push_reply("tour", Some(json!({"success": true})));
    let preset = invoke(
        &tools,
        "gui_tour",
        json!({"action": "start", "preset": "quick"}),
    )
    .await;
    assert_eq!(preset["success"], true);
    assert_eq!(
        fake.last_request().1,
        json!({"action": "start", "surface": "app", "preset": "quick"})
    );
    for (arguments, needle) in [
        (json!({"action": "dance"}), "action must be one of"),
        (
            json!({"action": "targets", "surface": "hologram"}),
            "surface must be one of",
        ),
        (
            json!({"action": "show", "selector": "#a", "side": "diagonal"}),
            "side must be one of",
        ),
        (json!({"action": "show"}), "show needs"),
        (
            json!({"action": "start", "surface": "preview"}),
            "surface='app'",
        ),
        (json!({"action": "start", "steps": []}), "non-empty steps"),
        (
            json!({"action": "start", "steps": [{"selector": "#a"}, "nope"]}),
            "steps[1] must be an object",
        ),
        (
            json!({"action": "start", "steps": [{"selector": "#a"}, {}]}),
            "steps[1] needs",
        ),
        (
            json!({"action": "start", "preset": "medium"}),
            "preset must be one of",
        ),
        (
            json!({"action": "start", "preset": "quick", "steps": [{"text": "hi"}]}),
            "not both",
        ),
    ] {
        let result = invoke(&tools, "gui_tour", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{result}"
        );
    }
    fake.push_reply("tour", Some(Value::String(String::new())));
    let timeout = invoke(&tools, "gui_tour", json!({"action": "targets"})).await;
    assert!(timeout["error"].as_str().unwrap().contains("timed out"));

    let tip = invoke(
        &tools,
        "show_tip",
        json!({"text": "  The model name is a button  ", "selector": "  #model  "}),
    )
    .await;
    assert_eq!(tip, json!({"success": true, "selector": "#model"}));
    assert_eq!(
        fake.last_event(),
        (
            "tip.show".to_owned(),
            json!({"selector": "#model", "text": "The model name is a button"})
        )
    );
    for (arguments, needle) in [
        (json!({"text": "", "selector": "#a"}), "tip needs text"),
        (
            json!({"text": "Hi", "selector": " "}),
            "tip needs a selector",
        ),
        (
            json!({"text": "Hi", "selector": "#a", "side": "diagonal"}),
            "side must be one of",
        ),
    ] {
        let result = invoke(&tools, "show_tip", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{result}"
        );
    }

    let accent = invoke(&tools, "set_theme", json!({"accent": "chartreuse"})).await;
    assert_eq!(accent["success"], false);
    assert!(
        accent["available"]
            .as_array()
            .unwrap()
            .contains(&json!("violet"))
    );
    assert!(
        accent["available"]
            .as_array()
            .unwrap()
            .contains(&json!("theme"))
    );
    let mode = invoke(&tools, "set_theme", json!({"mode": "dim"})).await;
    assert_eq!(mode["success"], false);
    assert_eq!(mode["available"], json!(["light", "dark", "system"]));
    let missing = invoke(&tools, "set_theme", json!({})).await;
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("Pass at least one")
    );

    fake.push_reply(
        "set_theme",
        Some(json!({"success": false, "error": "Unknown layout", "available": ["sidebar-left"]})),
    );
    let applied = invoke(
        &tools,
        "set_theme",
        json!({"layout": " cockpit ", "accent": "#8A2BE2"}),
    )
    .await;
    assert_eq!(
        applied,
        json!({"success": false, "error": "Unknown layout", "available": ["sidebar-left"]})
    );
    let (method, payload) = fake.last_request();
    assert_eq!(method, "set_theme");
    assert_eq!(payload, json!({"accent": "#8A2BE2", "layout": "cockpit"}));

    fake.push_reply(
        "set_theme",
        Some(json!({"success": true, "picked": {"layout": "terminal-deck"}})),
    );
    let picked = invoke(&tools, "set_theme", json!({"picker": "layout"})).await;
    assert_eq!(picked["success"], true);
    assert_eq!(fake.last_request().1, json!({"picker": "layout"}));
    let both = invoke(
        &tools,
        "set_theme",
        json!({"picker": "layout", "accent": "violet"}),
    )
    .await;
    assert!(
        both["error"]
            .as_str()
            .unwrap()
            .contains("pass picker alone")
    );

    fake.push_reply(
        "window.read",
        Some(json!({"window": {"app": "Figma"}, "frontmost": {"app": "Figma"}, "platform": "darwin"})),
    );
    let window = invoke(&tools, "read_window_below", json!({})).await;
    assert_eq!(window["window"]["app"], "Figma");
    assert_eq!(fake.last_request().0, "window.read");
    fake.push_reply("window.read", Some(json!("plain words")));
    let text = invoke(&tools, "read_window_below", json!({})).await;
    assert_eq!(text, json!({"text": "plain words"}));
}

#[tokio::test]
async fn desktop_project_store_create_list_and_switch() {
    let fixture = Fixture::new();
    let folders = fixture.profile.join("folders");
    let foreground = folders.join("foreground");
    let background = folders.join("background");
    std::fs::create_dir_all(&foreground).unwrap();
    std::fs::create_dir_all(&background).unwrap();

    let fake = FakeDesktop::available();
    *fake.move_reply.lock().unwrap() = WorkspaceMove::Moved;
    let mut tools = Tools::new(false, &[Toolset::PROJECT], None, &fixture.profile)
        .with_desktop_backend(Arc::new(fake.clone()));
    tools.scope_process_registry(&SessionId::try_from("gui-session".to_owned()).unwrap());

    let empty = invoke(&tools, "desktop_project", json!({"action": "list"})).await;
    assert_eq!(empty, json!({"active_id": null, "projects": []}));
    let bad = invoke(&tools, "desktop_project", json!({"action": "rename"})).await;
    assert_eq!(bad["success"], false);
    assert!(
        bad["error"]
            .as_str()
            .unwrap()
            .contains("action must be one of")
    );
    let missing_name = invoke(&tools, "desktop_project", json!({"action": "create"})).await;
    assert_eq!(missing_name["error"], "name is required");

    let created = invoke(
        &tools,
        "desktop_project",
        json!({"action": "create", "name": "Foreground", "path": foreground.to_string_lossy()}),
    )
    .await;
    assert_eq!(created["success"], true);
    let foreground_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["slug"], "foreground");
    assert_eq!(
        created["primary_path"].as_str().unwrap(),
        foreground.to_string_lossy()
    );
    // Idempotent create by primary path reuses the project.
    let again = invoke(
        &tools,
        "desktop_project",
        json!({"action": "create", "name": "Other", "path": foreground.to_string_lossy()}),
    )
    .await;
    assert_eq!(again["id"], foreground_id);
    let background_created = invoke(
        &tools,
        "desktop_project",
        json!({"action": "create", "name": "Background", "path": background.to_string_lossy()}),
    )
    .await;
    let background_id = background_created["id"].as_str().unwrap().to_owned();

    // Create only creates: the active pointer stays untouched.
    let listed = invoke(&tools, "desktop_project", json!({"action": "list"})).await;
    assert_eq!(listed["active_id"], Value::Null);
    assert_eq!(listed["projects"].as_array().unwrap().len(), 2);

    // A live GUI session moves; the profile-global pointer stays untouched.
    let switched = invoke(
        &tools,
        "desktop_project",
        json!({"action": "switch", "name": "BACKGROUND"}),
    )
    .await;
    assert_eq!(switched["success"], true);
    assert_eq!(switched["id"], background_id);
    assert_eq!(switched["moved"], true);
    assert!(switched.get("not_moved_reason").is_none());
    let (method, move_payload) = fake.last_request();
    assert_eq!(method, "move_workspace");
    assert_eq!(move_payload["task_id"], "gui-session");
    assert_eq!(move_payload["path"], background.to_string_lossy().as_ref());
    assert_eq!(move_payload["name"], "Background");
    let listed = invoke(&tools, "desktop_project", json!({"action": "list"})).await;
    assert_eq!(listed["active_id"], Value::Null);

    // Without a live session callback the switch updates the profile active pointer.
    let mut cli_tools = Tools::new(false, &[Toolset::PROJECT], None, &fixture.profile);
    cli_tools.scope_process_registry(&SessionId::try_from("cli-session".to_owned()).unwrap());
    let switched = invoke(
        &cli_tools,
        "desktop_project",
        json!({"action": "switch", "name": foreground_id}),
    )
    .await;
    assert_eq!(switched["moved"], false);
    assert!(
        switched["not_moved_reason"]
            .as_str()
            .unwrap()
            .contains("no live GUI session")
    );
    let listed = invoke(&cli_tools, "desktop_project", json!({"action": "list"})).await;
    assert_eq!(listed["active_id"], foreground_id);
    assert_eq!(
        listed["projects"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["active"] == true)
            .count(),
        1
    );
    let unknown = invoke(
        &cli_tools,
        "desktop_project",
        json!({"action": "switch", "name": "nope"}),
    )
    .await;
    assert_eq!(unknown["success"], false);
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("no project matching")
    );

    // Pending move reports the deferred note and leaves the pointer alone.
    let deferred = FakeDesktop::available();
    *deferred.move_reply.lock().unwrap() = WorkspaceMove::Pending;
    let project = hermes_tools::desktop_project::DesktopProjectTool::new(&fixture.profile)
        .with_backend(Arc::new(deferred))
        .with_session_id(Some("gui-session".to_owned()));
    let pending = deserialize(&project.invoke(&json!({"action": "switch", "name": "Foreground"})));
    assert_eq!(pending["moved"], "pending");
    assert!(
        pending["note"]
            .as_str()
            .unwrap()
            .contains("when this turn ends")
    );
}

fn seed_plugin(profile: &Path, name: &str, platforms: &str) {
    let dir = profile.join("plugins").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        format!(
            "name: {name}\nversion: 1.0.0\ndescription: Drives {name}\ntier: official\nplatforms: {platforms}\nprovides_tools: [render]\n"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn manage_catalog_searches_and_installs_over_local_stores_with_a_card() {
    let fixture = Fixture::new();
    seed_plugin(&fixture.profile, "blender", "[darwin, linux, windows]");
    seed_plugin(&fixture.profile, "winonly", "[windows]");
    seed_plugin(&fixture.profile, "maconly", "[darwin]");
    let unsupported = if cfg!(windows) { "maconly" } else { "winonly" };
    let skill_dir = fixture.profile.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Useful demo skill\n---\n# Demo\nBody\n",
    )
    .unwrap();
    fixture.config("plugins:\n  disabled: [blender]\n");

    // Off the desktop the tool points at the CLI and opens no card.
    let offline = Tools::new(false, &[Toolset::CATALOG], None, &fixture.profile);
    let result = invoke(
        &offline,
        "manage_catalog",
        json!({"action": "search", "query": "blender"}),
    )
    .await;
    assert_eq!(result["error"], hermes_tools::catalog::NOT_HERE);

    let fake = FakeDesktop::available();
    let tools = Tools::new(false, &[Toolset::CATALOG], None, &fixture.profile)
        .with_desktop_backend(Arc::new(fake.clone()));
    let searched = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "search", "query": "blender", "kind": "plugin"}),
    )
    .await;
    assert_eq!(searched["results"][0]["id"], "blender");
    assert_eq!(searched["results"][0]["kind"], "plugin");
    assert_eq!(searched["results"][0]["installed"], true);
    let skills = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "search", "query": "demo", "kind": "skill"}),
    )
    .await;
    assert_eq!(skills["results"][0]["id"], "demo");
    assert_eq!(skills["results"][0]["kind"], "skill");

    let invalid = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "install", "items": [{"kind": "plugin", "id": "x"}], "profile": "work"}),
    )
    .await;
    assert!(
        invalid["error"]
            .as_str()
            .unwrap()
            .contains("unknown parameter(s) profile")
    );

    fake.push_card(Some(
        json!({"targets": [{"name": "blender", "status": "approved"}]}),
    ));
    let installed = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "install", "items": [
            {"kind": "plugin", "id": "blender"},
            {"kind": "plugin", "id": unsupported},
            {"kind": "plugin", "id": "nope"}
        ]}),
    )
    .await;
    let rows = installed["targets"].as_array().unwrap();
    assert_eq!(rows[0]["state"], "connected", "{installed}");
    assert_eq!(rows[0]["target_profile"], "profile");
    assert_eq!(rows[0]["tools"], json!(["render"]));
    assert_eq!(rows[1]["state"], "failed");
    assert!(
        rows[1]["detail"]
            .as_str()
            .unwrap()
            .contains("unavailable on")
    );
    assert_eq!(rows[2]["state"], "failed");
    assert!(
        rows[2]["detail"]
            .as_str()
            .unwrap()
            .contains("no catalog plugin")
    );
    // The card carried only the pending row.
    let (method, card) = fake.last_request();
    assert_eq!(method, "connection.card");
    assert_eq!(card["targets"].as_array().unwrap().len(), 1);
    assert_eq!(card["targets"][0]["name"], "blender");
    // The approved plugin was enabled and removed from plugins.disabled.
    let config =
        doc::parse_document(&std::fs::read_to_string(fixture.profile.join("config.yaml")).unwrap())
            .unwrap();
    assert!(
        doc::get_path(&config, "plugins.enabled")
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap()
            .contains(&json!("blender"))
    );
    let disabled = doc::get_path(&config, "plugins.disabled")
        .unwrap()
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    assert!(!disabled.contains(&json!("blender")));

    // A skill row that already exists locally connects without enabling anything.
    fake.push_card(Some(
        json!({"targets": [{"name": "demo", "status": "approved"}]}),
    ));
    let skill = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "install", "items": [{"kind": "skill", "id": "demo"}]}),
    )
    .await;
    assert_eq!(skill["targets"][0]["state"], "connected");
    assert!(
        skill["targets"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("already installed")
    );

    // A card timeout leaves the pending row not_connected with the deadline settle reason.
    fake.push_card(None);
    let timeout = invoke(
        &tools,
        "manage_catalog",
        json!({"action": "install", "items": [{"kind": "plugin", "id": "blender"}]}),
    )
    .await;
    assert_eq!(timeout["targets"][0]["state"], "not_connected");
    assert_eq!(timeout["settled_by"], "deadline");
}

#[tokio::test]
async fn manage_connections_validates_and_routes_hosted_and_mcp_actions() {
    let fixture = Fixture::new();
    fixture.config(
        "mcp_servers:\n  paper:\n    command: paper-mcp\n    enabled: false\n    disabled: true\n  linear:\n    url: https://mcp.linear.app/mcp\n",
    );

    // Default hosted gateway is fail-closed.
    let offline = Tools::new(false, &[Toolset::CONNECTIONS], None, &fixture.profile);
    let status = invoke(&offline, "manage_connections", json!({"action": "status"})).await;
    assert_eq!(
        status["error"],
        "Connectors are not available in this session."
    );

    // Validation errors happen before any gateway call.
    for (arguments, needle) in [
        (json!({"action": "connect"}), "requires 'connectors'"),
        (
            json!({"action": "disconnect", "connectors": ["gmail"]}),
            "action must be one of",
        ),
        (
            json!({"action": "install", "connectors": ["gmail"]}),
            "MCP action",
        ),
        (
            json!({"action": "connect", "connectors": [{"name": "linear", "mcp": true}]}),
            "managed-connector action",
        ),
        (
            json!({"action": "install", "connectors": [{"name": "linear", "mcp": true}]}),
            "empty catalog",
        ),
        (
            json!({"action": "connect", "connectors": [{"name": "gmail", "alias": "Bad_Name"}]}),
            "not a valid account name",
        ),
        (
            json!({"action": "connect", "connectors": [{"name": "gmail", "alias": "work"}, "linear"]}),
            "takes that one target only",
        ),
        (
            json!({"action": "rename", "connectors": [{"name": "gmail", "alias": "work"}]}),
            "rename takes exactly one target",
        ),
        (
            json!({"action": "rename", "connectors": [{"name": "gmail", "alias": "work", "to": "BAD"}]}),
            "not a valid account name",
        ),
    ] {
        let result = invoke(&offline, "manage_connections", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains(needle)),
            "{result}"
        );
    }

    // Hosted status/connect/display/rename route through the injected gateway client.
    let hosted = FakeHosted {
        available: true,
        connectors: Arc::new(Mutex::new(vec![
            json!({"connector": "gmail", "enabled": true, "connected": false}),
            json!({"connector": "linear", "enabled": true, "connected": true}),
        ])),
        connect_rows: Arc::new(Mutex::new(vec![json!({
            "connector": "gmail",
            "status": "initiated",
            "connect_url": "https://connect.example/gmail",
            "instruction": "finish authorizing gmail"
        })])),
        calls: Arc::default(),
    };
    let tools = Tools::new(false, &[Toolset::CONNECTIONS], None, &fixture.profile)
        .with_hosted_connectors(Arc::new(hosted.clone()));
    let filtered = invoke(
        &tools,
        "manage_connections",
        json!({"action": "status", "connectors": ["GMAIL"]}),
    )
    .await;
    assert_eq!(
        filtered["connectors"],
        json!([{"connector": "gmail", "enabled": true, "connected": false}])
    );
    assert!(
        filtered["hint"]
            .as_str()
            .unwrap()
            .contains("CONNECTION_REQUIRED")
    );
    let unknown = invoke(
        &tools,
        "manage_connections",
        json!({"action": "status", "connectors": ["slack"]}),
    )
    .await;
    assert!(
        unknown["unknown"]["slack"]
            .as_str()
            .unwrap()
            .contains("not a connector slug")
    );
    let connected = invoke(
        &tools,
        "manage_connections",
        json!({"action": "connect", "connectors": ["gmail"]}),
    )
    .await;
    assert_eq!(connected["status"], "initiated");
    assert_eq!(connected["targets"][0]["state"], "initiated");
    assert_eq!(
        connected["targets"][0]["connect_url"],
        "https://connect.example/gmail"
    );
    assert!(
        connected["note"]
            .as_str()
            .unwrap()
            .contains("Show each connect_url")
    );
    let renamed = invoke(
        &tools,
        "manage_connections",
        json!({"action": "rename", "connectors": [{"name": "gmail", "alias": "work", "to": "home"}]}),
    )
    .await;
    assert_eq!(renamed["renamed"]["alias"], "home");
    let display_off_desktop = invoke(
        &tools,
        "manage_connections",
        json!({"action": "display", "connectors": ["gmail"]}),
    )
    .await;
    assert!(
        display_off_desktop["note"]
            .as_str()
            .unwrap()
            .contains("desktop app")
    );

    // With a desktop backend, display shows the card and reports newly connected slugs.
    let fake = FakeDesktop::available();
    fake.push_card(Some(json!({"said": " maybe later "})));
    let desktop_tools = tools.with_desktop_backend(Arc::new(fake.clone()));
    hosted
        .connectors
        .lock()
        .unwrap()
        .push(json!({"connector": "slack", "condensed": false, "connected": true}));
    let displayed = invoke(
        &desktop_tools,
        "manage_connections",
        json!({"action": "display", "connectors": ["gmail", "slack"]}),
    )
    .await;
    assert_eq!(displayed["suggested"], json!(["gmail", "slack"]));
    assert_eq!(displayed["said"], "maybe later");
    assert!(
        displayed["connected"]
            .as_array()
            .unwrap()
            .contains(&json!("linear"))
    );
    let (method, card) = fake.last_request();
    assert_eq!(method, "connection.card");
    assert_eq!(card["display"]["suggested"], json!(["gmail", "slack"]));
    assert_eq!(card["targets"], json!([]));

    // MCP enable flips `enabled` and drops the legacy `disabled` key in the existing config store.
    let enabled = invoke(
        &offline,
        "manage_connections",
        json!({"action": "enable", "connectors": [{"name": "paper", "mcp": true}]}),
    )
    .await;
    assert_eq!(enabled["targets"][0]["state"], "connected");
    assert_eq!(enabled["targets"][0]["detail"], "enabled");
    let config =
        doc::parse_document(&std::fs::read_to_string(fixture.profile.join("config.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        doc::get_path(&config, "mcp_servers.paper.enabled").unwrap(),
        Some(&json!(true))
    );
    assert!(
        doc::get_path(&config, "mcp_servers.paper.disabled")
            .unwrap()
            .is_none()
    );

    // Authorize without a token reports the actionable stdio refusal; a cached token file makes
    // it connected.
    let authorize = invoke(
        &offline,
        "manage_connections",
        json!({"action": "authorize", "connectors": [{"name": "paper", "mcp": true}]}),
    )
    .await;
    assert_eq!(authorize["targets"][0]["state"], "failed");
    assert!(
        authorize["targets"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("stdio servers authenticate"),
        "{authorize}"
    );
    let token_dir = fixture.profile.join("mcp-tokens");
    std::fs::create_dir_all(&token_dir).unwrap();
    std::fs::write(
        token_dir.join("paper.json"),
        json!({"access_token": "tok", "token_type": "Bearer"}).to_string(),
    )
    .unwrap();
    let authorized = invoke(
        &offline,
        "manage_connections",
        json!({"action": "authorize", "connectors": [{"name": "paper", "mcp": true}]}),
    )
    .await;
    assert_eq!(authorized["targets"][0]["state"], "connected");
}

#[tokio::test]
async fn setup_beat_runs_the_onboarding_state_machine_with_cards() {
    let fixture = Fixture::new();
    let facts = Facts {
        os: "macos".to_owned(),
        arch: "arm64".to_owned(),
        machine_kind: "Mac".to_owned(),
        plugins: vec!["blender".to_owned()],
        tours: true,
        ..Facts::default()
    };
    let fake = FakeDesktop::available();
    let hosted = FakeHosted {
        available: true,
        connectors: Arc::new(Mutex::new(vec![
            json!({"connector": "slack", "connected": true}),
            json!({"connector": "linear", "connected": false}),
        ])),
        ..FakeHosted::default()
    };
    let tool = SetupBeatTool::new(&fixture.profile)
        .with_backend(Arc::new(fake.clone()))
        .with_hosted(Arc::new(hosted))
        .with_session_id(Some("onboarding-session".to_owned()));

    // Before a run exists the tool refuses cleanly.
    let missing = deserialize(&tool.invoke(&json!({"beat": "next"})));
    assert_eq!(missing["error"], "Onboarding is not running in this chat.");
    let bad_beat = deserialize(&tool.invoke(&json!({"beat": "dance"})));
    assert!(
        bad_beat["error"]
            .as_str()
            .unwrap()
            .contains("beat must be one of")
    );

    setup_beat::start_onboarding(&fixture.profile, "onboarding-session", facts).unwrap();

    // `next` shows the name card; words typed while it waits are the name.
    fake.push_card(Some(json!({"said": "Ada"})));
    let name = deserialize(&tool.invoke(&json!({"beat": "next"})));
    assert_eq!(name["beat"], "name");
    assert_eq!(name["answer"], json!({"name": "Ada"}));
    assert_eq!(name["said"], "Ada");
    assert_eq!(name["next"], "theme");
    assert!(
        name["reminder"]
            .as_str()
            .unwrap()
            .contains("They go by Ada")
    );
    let (method, card) = fake.last_request();
    assert_eq!(method, "connection.card");
    assert_eq!(card["beat"], "name");
    assert_eq!(card["question"], "What should I call you?");
    assert_eq!(card["card"], json!({}));

    // Theme/layout are applied by set_theme, not recorded by value.
    let theme_value = deserialize(&tool.invoke(&json!({"beat": "theme", "value": "violet"})));
    assert!(
        theme_value["error"]
            .as_str()
            .unwrap()
            .contains("Apply the theme with set_theme")
    );
    let skipped_theme = deserialize(&tool.invoke(&json!({"beat": "theme", "skip": true})));
    assert_eq!(skipped_theme["recorded"], "theme");
    assert_eq!(skipped_theme["skipped"], true);
    assert_eq!(skipped_theme["next"], "layout");
    let layout_value =
        deserialize(&tool.invoke(&json!({"beat": "layout", "value": "sidebar-left"})));
    assert!(
        layout_value["error"]
            .as_str()
            .unwrap()
            .contains("Apply the layout with set_theme")
    );
    fake.push_card(Some(json!({"answer": {"layout": "sidebar-left"}})));
    let layout = deserialize(&tool.invoke(&json!({"beat": "next"})));
    assert_eq!(layout["answer"]["layout"], "sidebar-left");
    assert_eq!(layout["next"], "connectors");
    let (_, layout_card) = fake.last_request();
    assert_eq!(layout_card["beat"], "layout");
    assert_eq!(layout_card["card"]["options"][0]["id"], "sidebar-left");

    // The connectors card is refused until the model offers a look-around once.
    let offer = deserialize(&tool.invoke(&json!({"beat": "next"})));
    assert_eq!(offer["error"], "offer first");
    assert!(offer["reminder"].as_str().unwrap().contains("offer once"));
    assert!(
        offer["reminder"]
            .as_str()
            .unwrap()
            .contains("linear, slack")
    );
    let unlisted =
        deserialize(&tool.invoke(&json!({"beat": "connectors", "suggest": ["github", "slack"]})));
    assert_eq!(unlisted["error"], "not connectors here");
    assert!(
        unlisted["reminder"]
            .as_str()
            .unwrap()
            .contains("No card shown: github cannot")
    );
    fake.push_card(Some(
        json!({"answer": {"connected": ["slack"], "newly_connected": ["slack"]}}),
    ));
    let connectors =
        deserialize(&tool.invoke(&json!({"beat": "connectors", "suggest": ["slack"]})));
    assert_eq!(connectors["answer"]["connected"], json!(["slack"]));
    assert_eq!(connectors["next"], "plugins");
    assert!(
        connectors["reminder"]
            .as_str()
            .unwrap()
            .contains("Connected: slack")
    );

    // Plugins card records installed plugins from the profile store.
    fake.push_card(Some(json!({"answer": {"installed": ["blender"]}})));
    let plugins = deserialize(&tool.invoke(&json!({"beat": "plugins"})));
    assert_eq!(plugins["answer"]["installed"], json!(["blender"]));
    assert_eq!(plugins["next"], "tour");
    assert!(
        plugins["reminder"]
            .as_str()
            .unwrap()
            .contains("Installed plugins: blender")
    );

    // Tour accepts a value (including skip) and advances to build.
    let tour = deserialize(&tool.invoke(&json!({"beat": "tour", "value": "skip"})));
    assert_eq!(tour["recorded"], "tour");
    assert_eq!(tour["next"], "build");
    assert!(tour["reminder"].as_str().unwrap().contains("No tour."));

    // Build picks are validated against eligible task ids and labels.
    let no_picks = deserialize(&tool.invoke(&json!({"beat": "build"})));
    assert!(no_picks["error"].as_str().unwrap().contains("notes"));
    let bad_pick = deserialize(&tool.invoke(&json!({
        "beat": "build",
        "options": [{"id": "hermes", "label": "x"}]
    })));
    assert!(
        bad_pick["error"]
            .as_str()
            .unwrap()
            .contains("added last by itself")
    );
    fake.push_card(Some(json!({"answer": {"build": "notes"}})));
    let build = deserialize(&tool.invoke(&json!({
        "beat": "build",
        "options": [{"id": "notes", "label": "Notes to wiki"}]
    })));
    assert_eq!(build["completed"], true);
    assert_eq!(build["beat"], "build");
    let (_, build_card) = fake.last_request();
    let options = build_card["card"]["options"].as_array().unwrap();
    assert_eq!(options[0], json!({"id": "notes", "label": "Notes to wiki"}));
    assert_eq!(
        options.last().unwrap(),
        &json!({"id": "hermes", "label": "Explain how Hermes works"})
    );

    // The run is complete and a final done answers completed.
    let done = deserialize(&tool.invoke(&json!({"beat": "done"})));
    assert_eq!(done["completed"], true);
    assert!(
        done["reminder"]
            .as_str()
            .unwrap()
            .contains("Onboarding is complete")
    );
    let record = setup_beat::load_record(&fixture.profile, "onboarding-session").unwrap();
    assert_eq!(record.phase, "complete");
    assert_eq!(record.picks.name.as_deref(), Some("Ada"));
    assert_eq!(record.picks.layout.as_deref(), Some("sidebar-left"));
    assert_eq!(record.picks.build.as_deref(), Some("notes"));

    // `done` cannot end onboarding early.
    let fresh_profile = Fixture::new();
    setup_beat::start_onboarding(&fresh_profile.profile, "s2", Facts::default()).unwrap();
    let fresh = SetupBeatTool::new(&fresh_profile.profile)
        .with_backend(Arc::new(FakeDesktop::available()))
        .with_session_id(Some("s2".to_owned()));
    let refused = deserialize(&fresh.invoke(&json!({"beat": "done"})));
    assert!(refused["error"].as_str().unwrap().contains("Skip setup"));
    let ended = setup_beat::end_onboarding(&fresh_profile.profile, "s2").unwrap();
    assert_eq!(ended.phase, "skipped");
    let after = deserialize(&fresh.invoke(&json!({"beat": "next"})));
    assert!(
        after["error"]
            .as_str()
            .unwrap()
            .contains("Onboarding is over")
    );
}
