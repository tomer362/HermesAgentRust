#![forbid(unsafe_code)]
//! Registry, toolset, config, approval-metadata and computer-use loopback-adjacent tests.

use std::sync::Arc;

use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::browser;
use hermes_tools::computer_use::{FakeComputerUseBackend, UIElement};
use hermes_tools::registry::{self, EffectClass, Toolset};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    profile: std::path::PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), config).unwrap();
        Self {
            _temp: temp,
            profile,
        }
    }
}

fn parse(output: &str) -> Value {
    serde_json::from_str(output).unwrap_or_else(|error| panic!("bad JSON: {output}: {error}"))
}

#[test]
fn registry_toolsets_definitions_effects_and_config_gating() {
    let fixture = Fixture::new(
        "browser:\n  cdp_url: ws://127.0.0.1:9222/devtools/browser/test\n  allow_private_urls: false\ncomputer_use:\n  permission_mode: bounded\n",
    );
    let tools = Tools::new(
        false,
        &[
            Toolset::BROWSER_CDP,
            Toolset::BROWSER_USE,
            Toolset::BROWSER,
            Toolset::COMPUTER_USE,
        ],
        None,
        &fixture.profile,
    );
    for name in [
        "browser_cdp",
        "browser_dialog",
        "browser_exec",
        "browser_vault",
        "computer_use",
    ] {
        assert!(tools.has_tool(name), "missing {name}");
        assert!(registry::lookup(name).is_some(), "unregistered {name}");
    }
    assert_eq!(registry::toolset_of("browser_cdp"), Some("browser-cdp"));
    assert_eq!(registry::toolset_of("browser_dialog"), Some("browser-cdp"));
    assert_eq!(registry::toolset_of("browser_exec"), Some("browser-use"));
    assert_eq!(registry::toolset_of("browser_vault"), Some("browser"));
    assert_eq!(registry::toolset_of("computer_use"), Some("computer_use"));
    assert!(registry::toolset_names().any(|name| name == "browser-cdp"));
    assert!(registry::toolset_names().any(|name| name == "computer_use"));
    for name in [
        "browser_cdp",
        "browser_dialog",
        "browser_exec",
        "browser_vault",
        "computer_use",
    ] {
        assert_eq!(
            registry::lookup(name).unwrap().effect,
            EffectClass::External,
            "{name}"
        );
    }
    let definitions = tools.definitions().unwrap();
    let names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap())
        .collect();
    for name in [
        "browser_cdp",
        "browser_dialog",
        "browser_exec",
        "browser_vault",
        "computer_use",
    ] {
        assert!(names.contains(&name), "missing definition {name}");
    }
    let computer = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "computer_use")
        .unwrap();
    assert_eq!(
        computer["function"]["parameters"]["required"],
        json!(["action"])
    );
    assert!(
        computer["function"]["parameters"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "capture")
    );
    let cdp = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "browser_cdp")
        .unwrap();
    assert_eq!(cdp["function"]["parameters"]["required"], json!(["method"]));
}

#[test]
fn browser_cdp_is_hidden_when_no_cdp_endpoint_is_configured() {
    let fixture = Fixture::new("browser:\n  allow_private_urls: true\n");
    let tools = Tools::new(
        false,
        &[Toolset::BROWSER_CDP, Toolset::BROWSER_USE],
        None,
        &fixture.profile,
    );
    assert!(!tools.has_tool("browser_cdp"));
    assert!(!tools.has_tool("browser_dialog"));
    // browser_exec is offered (upstream harness presence) and reports the missing endpoint at call time.
    assert!(tools.has_tool("browser_exec"));
}

#[test]
fn env_cdp_url_gates_browser_tools() {
    let fixture = Fixture::new("");
    std::fs::write(
        fixture.profile.join(".env"),
        "BROWSER_CDP_URL=ws://127.0.0.1:9222/devtools/browser/env\n",
    )
    .unwrap();
    assert_eq!(
        browser::configured_cdp_url(&fixture.profile).as_deref(),
        Some("ws://127.0.0.1:9222/devtools/browser/env")
    );
    assert!(browser::cdp_available(&fixture.profile));
}

#[tokio::test]
async fn computer_use_effect_classes_approval_metadata_and_fake_backend() {
    let fixture = Fixture::new("");
    let backend = Arc::new(
        FakeComputerUseBackend::new()
            .with_capture("iVBORw0KGgo=")
            .with_elements(vec![UIElement {
                index: 1,
                role: "AXButton".to_owned(),
                label: "OK".to_owned(),
                bounds: [1, 2, 30, 40],
                app: "FakeApp".to_owned(),
                pid: 1,
                window_id: 1,
                element_token: None,
            }]),
    );
    let tools = Tools::new(false, &[Toolset::COMPUTER_USE], None, &fixture.profile)
        .with_computer_use_backend(backend.clone());

    let capture = ToolCall {
        id: "c1".to_owned(),
        name: "computer_use".to_owned(),
        arguments: json!({"action": "capture", "mode": "som"}),
    };
    assert!(matches!(
        tools.prepare(&capture).unwrap(),
        ToolPreparation::Ready(ToolEffect::ReplaySafe)
    ));
    assert!(tools.external_request(&capture).is_none());
    let output = tools.invoke(&capture, &[] as &[Message]).await.unwrap();
    let parsed = parse(&output);
    assert_eq!(parsed["element_count"], 1);
    assert!(parsed["screenshot_b64"].is_string());

    let click = ToolCall {
        id: "c2".to_owned(),
        name: "computer_use".to_owned(),
        arguments: json!({"action": "click", "element": 1}),
    };
    assert!(matches!(
        tools.prepare(&click).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    let request = tools.external_request(&click).unwrap();
    assert_eq!(request.tool, "computer_use");
    assert_eq!(request.rule, "cua:click:background");

    let foreground = ToolCall {
        id: "c3".to_owned(),
        name: "computer_use".to_owned(),
        arguments: json!({"action": "type", "text": "hi", "delivery_mode": "foreground"}),
    };
    assert_eq!(
        tools.external_request(&foreground).unwrap().rule,
        "cua:type:foreground"
    );

    // Without an approval bypass or approve mode, destructive input fails closed at approval.
    assert_eq!(
        tools
            .approve_external(&SessionId::try_from("s1".to_owned()).unwrap(), &click)
            .await,
        ApprovalDecision::Unavailable
    );

    // Hard-blocked input is refused before touching the backend.
    let blocked = ToolCall {
        id: "c4".to_owned(),
        name: "computer_use".to_owned(),
        arguments: json!({"action": "key", "keys": "cmd+shift+backspace"}),
    };
    let blocked_output = tools.invoke(&blocked, &[] as &[Message]).await.unwrap();
    assert!(parse(&blocked_output).get("error").is_some());
    assert!(!backend.calls().iter().any(|call| call.starts_with("key")));

    // Under an explicit unattended approve mode, the call passes approval and reaches the backend.
    let fixture = Fixture::new("approvals:\n  single_query_mode: approve\n");
    let backend = Arc::new(FakeComputerUseBackend::new());
    let tools = Tools::new(false, &[Toolset::COMPUTER_USE], None, &fixture.profile)
        .with_computer_use_backend(backend.clone());
    let click = ToolCall {
        id: "c5".to_owned(),
        name: "computer_use".to_owned(),
        arguments: json!({"action": "click", "element": 1}),
    };
    assert_eq!(
        tools
            .approve_external(&SessionId::try_from("s2".to_owned()).unwrap(), &click)
            .await,
        ApprovalDecision::Approved
    );
    let output = tools.invoke(&click, &[] as &[Message]).await.unwrap();
    assert_eq!(parse(&output)["ok"], true);
    assert!(backend.calls().iter().any(|call| call.starts_with("click")));
}

#[tokio::test]
async fn browser_tools_owned_policy_does_not_require_workspace_approval() {
    let fixture = Fixture::new("browser:\n  cdp_url: ws://127.0.0.1:9222/devtools/browser/test\n");
    let tools = Tools::new(
        false,
        &[Toolset::BROWSER_CDP, Toolset::BROWSER_USE, Toolset::BROWSER],
        None,
        &fixture.profile,
    );
    for (name, arguments) in [
        ("browser_cdp", json!({"method": "Target.getTargets"})),
        ("browser_exec", json!({"code": "print(page_info())"})),
        ("browser_vault", json!({"action": "list"})),
    ] {
        let call = ToolCall {
            id: format!("b-{name}"),
            name: name.to_owned(),
            arguments,
        };
        assert!(matches!(
            tools.prepare(&call).unwrap(),
            ToolPreparation::Ready(ToolEffect::External)
        ));
        assert_eq!(
            tools
                .approve_external(&SessionId::try_from("s3".to_owned()).unwrap(), &call)
                .await,
            ApprovalDecision::Approved
        );
    }
}
