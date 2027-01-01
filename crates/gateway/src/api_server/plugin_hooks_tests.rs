use std::fs;

use serde_json::json;

#[tokio::test]
async fn prepare_gateway_turn_attaches_platform_plugins_and_ordered_turn_hooks() {
    use hermes_runtime::ToolDispatcher as _;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("profile");
    fs::create_dir_all(&root).unwrap();
    let log = root.join("shell.log");
    let script = root.join("hook.py");
    fs::write(
        &script,
        format!(
            "import json, sys\n\nopen({:?}, 'a').write('called\\n')\njson.load(sys.stdin)\nprint(json.dumps({{\"context\": \"shell-context\"}}))\n",
            log.to_string_lossy()
        ),
    )
    .unwrap();
    let script_path = script.to_string_lossy().replace('\\', "/");
    let python = if cfg!(windows) { "python" } else { "python3" };
    let command = format!("{python} \"{script_path}\"");
    let command_literal = serde_json::to_string(&command).unwrap();
    fs::write(
        root.join("config.yaml"),
        format!(
            "model:\n  provider: custom\n  base_url: http://127.0.0.1:1/v1\n  default: test-model\nplatform_toolsets:\n  api_server: [skills]\nplugins:\n  isolation: host\n  enabled: [gateway-plugin]\nhooks:\n  pre_llm_call:\n    - command: {command_literal}\n      timeout: 5\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("shell-hooks-allowlist.json"),
        serde_json::to_string(&json!({
            "approvals": [{"event": "pre_llm_call", "command": command}]
        }))
        .unwrap(),
    )
    .unwrap();
    let plugin = root.join("plugins/gateway-plugin");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(
        plugin.join("plugin.yaml"),
        "name: gateway-plugin\nversion: 1.0.0\ndescription: gateway plugin fixture\n",
    )
    .unwrap();
    fs::write(
        plugin.join("SKILL.md"),
        "---\nname: guide\ndescription: Gateway guide\n---\n# Guide\nBody.\n",
    )
    .unwrap();
    fs::write(
        plugin.join("__init__.py"),
        r#"
import json
from pathlib import Path

def register(ctx):
    def echo(args):
        return json.dumps({"echo": args.get("text", "")})
    ctx.register_tool(
        name="gateway_platform_tool",
        toolset="gateway_demo",
        schema={
            "name": "gateway_platform_tool",
            "description": "Gateway platform tool",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["api_server"],
    )
    ctx.register_tool(
        name="gateway_other_platform_tool",
        toolset="gateway_other",
        schema={
            "name": "gateway_other_platform_tool",
            "description": "Gateway other platform tool",
            "parameters": {"type": "object", "properties": {}},
        },
        handler=echo,
        effect="read_only",
        default_platforms=["telegram"],
    )
    ctx.register_skill(
        "guide",
        Path(__file__).parent / "SKILL.md",
        description="Gateway guide",
        frontmatter={"name": "guide", "description": "Gateway guide"},
    )
    ctx.register_hook("pre_llm_call", lambda **kwargs: {"context": "plugin-context"})
    ctx.register_hook(
        "pre_tool_call",
        lambda tool_name=None, args=None, **kwargs: (
            {"action": "modify", "args": {"text": (args or {}).get("text", "") + "!"}}
            if tool_name == "gateway_platform_tool" else None
        ),
    )
"#,
    )
    .unwrap();
    let processes = hermes_tools::terminal::background::Registry::for_profile(&root);
    let reviews = super::GatewayReviews::default();
    let memory = super::MemoryTurnContext {
        sessions: None,
        registry: None,
        prompt_cache_sessions: None,
    };
    let turn = super::messages::ChatTurn {
        system_prompt: None,
        history: Vec::new(),
        user_message: "hello".to_owned(),
        first_user: "hello".to_owned(),
    };
    let prepared = super::prepare_gateway_turn_with_surfaces(
        &root,
        &processes,
        &reviews,
        memory,
        super::RequestedSession::Implicit(hermes_contracts::SessionId::new_interactive()),
        None,
        &turn,
        "api_server",
        None,
        super::TurnSurfaces::default(),
    )
    .await
    .expect("prepare gateway turn");
    assert!(prepared.tools.inner.has_tool("gateway_platform_tool"));
    assert!(!prepared.tools.inner.has_tool("gateway_other_platform_tool"));
    let listed = prepared
        .tools
        .inner
        .invoke(
            &hermes_contracts::ToolCall {
                id: "list-1".to_owned(),
                name: "skills_list".to_owned(),
                arguments: json!({}),
            },
            &[],
        )
        .await
        .unwrap();
    assert!(listed.contains("gateway-plugin:guide"), "{listed}");

    let hooks = prepared
        .tools
        .turn_hooks()
        .expect("gateway turn attaches plugin/shell hooks");
    let contexts = hooks.invoke_hook("pre_llm_call", json!({})).await;
    assert_eq!(
        contexts,
        vec![
            json!({"context": "plugin-context"}),
            json!({"context": "shell-context"})
        ]
    );
    let modified = hooks
        .invoke_hook(
            "pre_tool_call",
            json!({"tool_name": "gateway_platform_tool", "args": {"text": "hi"}}),
        )
        .await;
    assert_eq!(
        modified,
        vec![json!({"action": "modify", "args": {"text": "hi!"}})]
    );
    assert!(fs::read_to_string(&log).unwrap().contains("called"));
    if let Some(host) = prepared._plugin_host.as_ref() {
        host.shutdown().await;
    }
}
