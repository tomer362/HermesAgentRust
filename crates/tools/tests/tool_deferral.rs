#![forbid(unsafe_code)]

use std::collections::BTreeSet;

use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolPreparation};
use hermes_tools::deferral::{
    BRIDGE_TOOL_NAMES, TOOL_CALL_NAME, TOOL_DESCRIBE_NAME, TOOL_SEARCH_NAME, ToolCatalog,
    ToolSearchConfig, ToolSpec, TriState, config_from_yaml, default_deferred_tool_names,
    is_deferrable_tool_name, normalize_tool_call_entries, validate_deferred_call_args,
};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};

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

fn tool_names(definitions: &[Value]) -> Vec<String> {
    definitions
        .iter()
        .filter_map(|definition| {
            definition
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

#[test]
fn config_parsing_defaults_clamps_and_explicit_yaml_opt_in() {
    assert_eq!(config_from_yaml("{}\n"), None);
    assert_eq!(config_from_yaml("tools:\n  other: true\n"), None);
    let explicit = config_from_yaml(
        "tools:\n  tool_search:\n    enabled: 'on'\n    threshold_pct: 250\n    search_default_limit: 99\n    max_search_limit: 90\n    listing: 'off'\n    listing_max_tokens: 5\n    defer: [todo_list, read_file]\n",
    )
    .expect("explicit tools.tool_search enables the seam");
    assert_eq!(explicit.enabled, TriState::On);
    assert_eq!(explicit.threshold_pct, 100.0);
    assert_eq!(explicit.max_search_limit, 50);
    assert_eq!(explicit.search_default_limit, 50);
    assert_eq!(explicit.listing, TriState::Off);
    assert_eq!(explicit.listing_max_tokens, 200);
    assert_eq!(
        explicit.defer_tools,
        Some(BTreeSet::from([
            "todo_list".to_owned(),
            "read_file".to_owned()
        ]))
    );

    let bool_config = ToolSearchConfig::from_value(Some(&json!(false)));
    assert_eq!(bool_config.enabled, TriState::Off);
    let defaults = ToolSearchConfig::default();
    assert_eq!(defaults.enabled, TriState::Auto);
    assert_eq!(
        defaults.effective_defer_tools(),
        default_deferred_tool_names()
    );
    assert!(default_deferred_tool_names().contains("todo_list"));
}

#[test]
fn deferrability_rules_cover_core_mcp_gui_and_explicit_list() {
    let defaults = ToolSearchConfig::default();
    assert!(is_deferrable_tool_name(
        "todo_list",
        Some("todo"),
        &defaults
    ));
    assert!(!is_deferrable_tool_name(
        "read_file",
        Some("file"),
        &defaults
    ));
    assert!(is_deferrable_tool_name(
        "mcp__linear__create_issue",
        Some("mcp-linear"),
        &defaults
    ));
    assert!(!is_deferrable_tool_name("tool_call", None, &defaults));
    assert!(is_deferrable_tool_name(
        "plugin_echo",
        Some("plugin"),
        &defaults
    ));
    let no_defer = ToolSearchConfig {
        defer_tools: Some(BTreeSet::new()),
        ..defaults.clone()
    };
    assert!(!is_deferrable_tool_name(
        "todo_list",
        Some("todo"),
        &no_defer
    ));
    assert!(is_deferrable_tool_name(
        "mcp__linear__create_issue",
        Some("mcp-linear"),
        &no_defer
    ));
    assert!(!is_deferrable_tool_name(
        "manage_catalog",
        Some("catalog"),
        &no_defer
    ));
}

#[tokio::test]
async fn bridge_definitions_hide_deferred_tools_and_search_describe_call_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = Tools::new(false, &[Toolset::TODO, Toolset::CLARIFY], None, dir.path());
    // Without config the eager tool list is preserved.
    assert_eq!(
        tool_names(&tools.definitions().unwrap()),
        ["todo_list", "clarify"]
    );
    tools.set_tool_search(ToolSearchConfig {
        enabled: TriState::On,
        ..ToolSearchConfig::default()
    });
    let definitions = tools.definitions().unwrap();
    let names = tool_names(&definitions);
    assert_eq!(
        names,
        ["clarify", "tool_search", "tool_describe", "tool_call"]
    );
    assert!(
        BRIDGE_TOOL_NAMES
            .iter()
            .all(|bridge| names.iter().any(|name| name == bridge))
    );
    let search_def = &definitions[1]["function"];
    assert!(
        search_def["description"]
            .as_str()
            .unwrap()
            .contains("1 additional tools")
    );
    assert!(
        search_def["description"]
            .as_str()
            .unwrap()
            .contains("todo_list")
    );
    assert!(tools.has_tool(TOOL_SEARCH_NAME));
    assert!(!tools.has_tool("todo_list"));

    // tool_search
    let searched = invoke(
        &tools,
        TOOL_SEARCH_NAME,
        json!({"queries": ["todo task list"], "limit": 2}),
    )
    .await;
    assert_eq!(searched["total_available"], 1, "{searched}");
    assert_eq!(
        searched["results"][0]["matches"],
        json!(["todo_list"]),
        "{searched}"
    );
    assert_eq!(
        searched["tools"]["todo_list"]["required"],
        json!([]),
        "{searched}"
    );
    let missing_query = invoke(&tools, TOOL_SEARCH_NAME, json!({"queries": []})).await;
    assert!(missing_query["error"].as_str().unwrap().contains("queries"));

    // tool_describe
    let described = invoke(
        &tools,
        TOOL_DESCRIBE_NAME,
        json!({"names": ["todo_list", "clarify", "ghost"]}),
    )
    .await;
    assert!(described["tools"]["todo_list"]["parameters"]["properties"]["todos"].is_object());
    assert!(
        described["errors"]["clarify"]
            .as_str()
            .unwrap()
            .contains("directly-listed tool")
    );
    assert_eq!(described["not_found"], json!(["ghost"]));
    assert!(
        described["hint"]
            .as_str()
            .unwrap()
            .contains("not currently available")
    );

    // tool_call executes the deferred tool and returns its ordinary result.
    let called = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "todo_list", "arguments": {"todos": "[]"}}]}),
    )
    .await;
    assert_eq!(called["todos"], json!([]));
    // Legacy single shape is accepted too.
    let legacy = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"name": "todo_list", "arguments": {}}),
    )
    .await;
    assert_eq!(legacy["todos"], json!([]));
}

#[tokio::test]
async fn deferred_call_validation_rejects_missing_wrong_types_and_wrong_door() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let config = ToolSearchConfig {
        enabled: TriState::On,
        defer_tools: Some(BTreeSet::from([
            "skill_view".to_owned(),
            "write_file".to_owned(),
            "terminal".to_owned(),
        ])),
        ..ToolSearchConfig::default()
    };
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let state = dir.path().join("state");
    let workspace = hermes_tools::workspace::Workspace::open(&project, &state).unwrap();
    let tools = Tools::new(
        false,
        &[
            Toolset::SKILLS,
            Toolset::CLARIFY,
            Toolset::FILE,
            Toolset::TERMINAL,
        ],
        Some(workspace),
        &profile,
    )
    .with_tool_search(config);

    let missing = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "skill_view", "arguments": {}}]}),
    )
    .await;
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("missing required argument(s): name"),
        "{missing}"
    );
    assert!(missing["error"].as_str().unwrap().contains("NOT invoked"));
    assert_eq!(missing["constraint"], "required");

    let wrong_type = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "skill_view", "arguments": {"name": 5}}]}),
    )
    .await;
    assert_eq!(wrong_type["constraint"], "type", "{wrong_type}");
    assert_eq!(wrong_type["path"], "arguments.name");
    assert!(
        wrong_type["error"]
            .as_str()
            .unwrap()
            .contains("failed argument validation")
    );

    let direct = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "clarify", "arguments": {}}]}),
    )
    .await;
    assert!(
        direct["error"]
            .as_str()
            .unwrap()
            .contains("directly-listed tool"),
        "{direct}"
    );
    let unknown = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "no_such_tool", "arguments": {}}]}),
    )
    .await;
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("not a known tool name"),
        "{unknown}"
    );
    let batch = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [
            {"name": "skill_view", "arguments": {"name": "a"}},
            {"name": "skill_view", "arguments": {"name": "b"}}
        ]}),
    )
    .await;
    assert!(
        batch["error"]
            .as_str()
            .unwrap()
            .contains("exactly one entry")
    );
    assert!(batch["error"].as_str().unwrap().contains("skill_view"));
    let bridge = invoke(
        &tools,
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "tool_search", "arguments": {}}]}),
    )
    .await;
    assert!(bridge["error"].as_str().unwrap().contains("bridge tool"));
    let malformed = invoke(&tools, TOOL_CALL_NAME, json!({"calls": "not json"})).await;
    assert!(
        malformed["error"]
            .as_str()
            .unwrap()
            .contains("not valid JSON")
    );

    // Approvals/effect checks unwrap the bridge call to the underlying tool.
    let write_wrap = call(
        "w",
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "write_file", "arguments": {"path": "out.txt", "content": "hi"}}]}),
    );
    let prepared = tools.prepare(&write_wrap).unwrap();
    assert!(matches!(
        prepared,
        ToolPreparation::Ready(hermes_runtime::ToolEffect::External)
    ));
    let terminal_wrap = call(
        "t",
        TOOL_CALL_NAME,
        json!({"calls": [{"name": "terminal", "arguments": {"command": "echo hi"}}]}),
    );
    assert!(tools.is_terminal(&terminal_wrap));
    let request = tools
        .external_request(&write_wrap)
        .expect("underlying write request");
    assert_eq!(request.tool, "write_file");
    assert_eq!(request.description, "Write workspace file out.txt");

    // Direct deferred calls remain dispatchable (seam is on definitions + bridge validation).
    let direct_write = invoke(
        &tools,
        "write_file",
        json!({"path": "out.txt", "content": "hi"}),
    )
    .await;
    assert_ne!(
        direct_write.get("error"),
        Some(&json!("not available")),
        "{direct_write}"
    );
}

#[test]
fn catalog_search_is_deterministic_and_source_aware() {
    let make = |name: &str, toolset: &str, description: &str| ToolSpec {
        name: name.to_owned(),
        toolset: Some(toolset.to_owned()),
        definition: json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": {"type": "object", "properties": {}, "required": []}
            }
        }),
    };
    let config = ToolSearchConfig {
        enabled: TriState::On,
        defer_tools: Some(BTreeSet::new()),
        ..ToolSearchConfig::default()
    };
    let catalog = ToolCatalog::new(
        vec![
            make(
                "create_issue",
                "mcp-linear",
                "Create a new issue in a team.",
            ),
            make("post_message", "mcp-slack", "Post a message to a channel."),
        ],
        config,
    );
    let result: Value =
        serde_json::from_str(&catalog.dispatch_search(&json!({"queries": ["linear"]}))).unwrap();
    assert_eq!(result["results"][0]["matches"], json!(["create_issue"]));
    let result: Value =
        serde_json::from_str(&catalog.dispatch_search(&json!({"queries": ["message"]}))).unwrap();
    assert_eq!(result["results"][0]["matches"], json!(["post_message"]));
    let none: Value =
        serde_json::from_str(&catalog.dispatch_search(&json!({"queries": ["zzzz"]}))).unwrap();
    assert_eq!(none["results"][0]["matches"], json!([]));
    let mcp_only: Value =
        serde_json::from_str(&catalog.dispatch_search(&json!({"queries": ["mcp"]}))).unwrap();
    assert_eq!(mcp_only["results"][0]["matches"], json!([]));
}

#[test]
fn normalization_and_validation_helpers_cover_edge_shapes() {
    assert!(normalize_tool_call_entries(&json!({})).is_err());
    let entries = normalize_tool_call_entries(&json!({
        "calls": [{"name": "todo_list", "arguments": " {\"todos\": []} "}]
    }))
    .unwrap();
    assert_eq!(
        entries,
        vec![("todo_list".to_owned(), json!({"todos": []}))]
    );
    let entries = normalize_tool_call_entries(&json!({
        "calls": {"name": "todo_list", "arguments": null}
    }))
    .unwrap();
    assert_eq!(entries, vec![("todo_list".to_owned(), json!({}))]);
    assert!(normalize_tool_call_entries(&json!({"calls": ["bad"]})).is_err());

    let specs = vec![ToolSpec {
        name: "deferred_probe".to_owned(),
        toolset: Some("mcp-probe".to_owned()),
        definition: json!({
            "type": "function",
            "function": {
                "name": "deferred_probe",
                "description": "probe",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "count": {"type": "integer"},
                        "tags": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["count"]
                }
            }
        }),
    }];
    let config = ToolSearchConfig::from_value(Some(&json!({"enabled": "on", "defer": []})));
    // Coercion applies before validation: "3" becomes 3 and bare "tag" becomes ["tag"].
    assert_eq!(
        validate_deferred_call_args(
            "deferred_probe",
            &json!({"count": "3", "tags": "tag"}),
            &specs,
            &config
        ),
        None
    );
    let missing = validate_deferred_call_args("deferred_probe", &json!({}), &specs, &config)
        .expect("missing required");
    assert!(missing.contains("missing required argument(s): count"));
    let wrong =
        validate_deferred_call_args("deferred_probe", &json!({"count": 3.5}), &specs, &config)
            .expect("wrong type");
    assert!(wrong.contains("constraint\":\"type") || wrong.contains("failed argument validation"));
}
