#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use hermes_config::document as doc;
use hermes_tools::plugins::{DiagnosticLevel, PLUGIN_SCHEMA_V1, PluginHost, PluginRuntimeOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_profile(config: &Value) -> TempDir {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("config.yaml"),
        doc::render_value(config, false),
    )
    .unwrap();
    temp
}

fn write_plugin(profile: &Path, dir: &str, manifest: &str, init: &str) {
    let plugin_dir = profile.join("plugins").join(dir);
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("plugin.yaml"), manifest).unwrap();
    fs::write(plugin_dir.join("__init__.py"), init).unwrap();
}

fn base_ambient() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for key in [
        "PATH",
        "HOME",
        "USER",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "SHELL",
        "TERM",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "OS",
        "SYSTEMDRIVE",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.to_owned(), value);
        }
    }
    env
}

fn default_options(profile: &Path, config: &Value) -> PluginRuntimeOptions {
    let mut options = PluginRuntimeOptions::from_config(profile, config);
    options.ambient_env = Some(base_ambient());
    options.start_timeout = Duration::from_secs(15);
    options.load_timeout = Duration::from_secs(15);
    options.hook_timeout = Duration::from_secs(15);
    options.tool_timeout = Duration::from_secs(15);
    options
}

fn host_config(enabled: &[&str]) -> Value {
    json!({
        "plugins": {
            "isolation": "host",
            "enabled": enabled,
            "disabled": [],
        }
    })
}

async fn load_host(profile: &Path, config: &Value) -> Arc<PluginHost> {
    Arc::new(
        PluginHost::load_with_options(profile, config.clone(), default_options(profile, config))
            .await,
    )
}

#[tokio::test]
async fn ctx_cli_commands_blueprints_session_env_and_dynamic_sections() {
    let config = host_config(&["feature"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "feature",
        "name: feature\nversion: 1.0.0\ndescription: feature surfaces\n",
        r#"
def register(ctx):
    ctx.register_cli_command(
        "demo-tool",
        help="Run the demo tool",
        setup_fn=lambda parser: None,
        handler_fn=lambda raw: f"cli:{raw}",
        description="Demo CLI subcommand",
    )
    ctx.register_automation_blueprint(
        "digest",
        title="Daily digest",
        description="Summarize the inbox",
        schedule_template="{minute} {hour} * * *",
        prompt_template="Summarize {topic}",
        slots=[
            {"name": "time", "type": "time", "label": "When", "default": "08:00"},
            {"name": "topic", "type": "text", "label": "Topic", "default": "mail"},
        ],
        skills=["feature:guide"],
        tags=["daily"],
    )
    # Invalid blueprint keys are rejected without breaking the load.
    ctx.register_automation_blueprint(
        "Bad Key",
        title="Bad",
        description="Bad",
        schedule_template="* * * * *",
        prompt_template="Do nothing",
    )
    ctx.register_session_env(
        ["PANE_ID", "SESSION_PANE"],
        lambda session_id: {
            "PANE_ID": f"pane-{session_id}",
            "SESSION_PANE": None,
            "UNDECLARED": "ignored",
        },
    )
    ctx.register_system_prompt_section("static-sec", "static guidance", max_chars=100)
    ctx.register_system_prompt_section(
        "dynamic-sec",
        lambda info: f"session={info.get('session_id')} model={info.get('model')}",
        max_chars=200,
    )
    ctx.register_system_prompt_section(
        "too-long",
        lambda info: "x" * 50,
        max_chars=10,
    )
"#,
    );
    let host = load_host(temp.path(), &config).await;
    assert_eq!(host.loaded_plugins().await, ["feature"]);
    assert!(
        host.diagnostics()
            .iter()
            .all(|diag| diag.level != DiagnosticLevel::Error),
        "{:?}",
        host.diagnostics()
    );

    let commands = host.cli_command_registrations().await;
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "demo-tool");
    assert_eq!(commands[0].help, "Run the demo tool");
    assert_eq!(commands[0].description, "Demo CLI subcommand");
    assert!(commands[0].has_handler);
    assert_eq!(
        host.execute_cli_command("demo-tool", "hello world")
            .await
            .unwrap(),
        Some("cli:hello world".to_owned())
    );
    assert!(
        host.execute_cli_command("missing", "")
            .await
            .unwrap_err()
            .to_string()
            .contains("not registered")
    );

    let blueprints = host.automation_blueprint_registrations().await;
    assert_eq!(blueprints.len(), 1, "{blueprints:?}");
    assert_eq!(blueprints[0].key, "feature:digest");
    assert_eq!(blueprints[0].title, "Daily digest");
    assert_eq!(blueprints[0].slots.len(), 2);
    assert_eq!(blueprints[0].skills, ["feature:guide"]);
    assert_eq!(blueprints[0].tags, ["daily"]);

    let env = host.session_env_registrations().await;
    assert_eq!(env.len(), 1);
    assert_eq!(env[0].names, ["PANE_ID", "SESSION_PANE"]);
    let names = host.session_env_names().await;
    assert!(names.contains("PANE_ID") && names.contains("SESSION_PANE"));
    let resolved = host.resolve_session_env("sess-1").await;
    assert_eq!(
        resolved.get("PANE_ID"),
        Some(&Some("pane-sess-1".to_owned()))
    );
    assert_eq!(resolved.get("SESSION_PANE"), Some(&None));
    assert!(!resolved.contains_key("UNDECLARED"));

    let rendered = host
        .system_prompt_sections_text_with_session(json!({
            "session_id": "sess-1",
            "model": "demo-model",
        }))
        .await
        .expect("sections");
    assert!(rendered.contains("static guidance"), "{rendered}");
    assert!(
        rendered.contains("session=sess-1 model=demo-model"),
        "{rendered}"
    );
    assert!(!rendered.contains("too-long"), "{rendered}");
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("exceeded max_chars")),
        "{:?}",
        host.diagnostics()
    );
    // The legacy helper evaluates callables with an empty session-info mapping.
    let legacy = host.system_prompt_sections_text().await.unwrap();
    assert!(legacy.contains("session=None model=None"), "{legacy}");
    host.shutdown().await;
}

#[tokio::test]
async fn portable_plugin_skills_and_mcp_servers_load_without_worker() {
    let config = host_config(&["demo.plugin"]);
    let temp = write_profile(&config);
    let root = temp.path().join("plugins/portable-demo");
    fs::create_dir_all(root.join("skills/digest")).unwrap();
    fs::write(
        root.join("skills/digest/SKILL.md"),
        "---\nname: digest\ndescription: Build a digest\n---\n# Digest\n",
    )
    .unwrap();
    fs::write(
        root.join("plugin.json"),
        serde_json::to_string(&json!({
            "$schema": PLUGIN_SCHEMA_V1,
            "name": "demo.plugin",
            "version": "1.0.0",
            "description": "Portable package",
            "extensions": {
                "com.nousresearch.hermes": {
                    "servers": {"local": {"trust": "untrusted", "timeout": 30}}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        root.join("mcp.json"),
        serde_json::to_string(&json!({
            "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
            "mcpServers": {
                "local": {
                    "type": "stdio",
                    "command": "./bin/server",
                    "args": ["${PLUGIN_ROOT}/data"],
                    "env": {"MODE": "portable"}
                },
                "remote": {
                    "type": "streamable-http",
                    "url": "https://mcp.example.test/mcp"
                },
                "escape": {
                    "type": "stdio",
                    "command": "./../outside"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let host = load_host(temp.path(), &config).await;
    assert_eq!(host.loaded_plugins().await, ["demo.plugin"]);
    assert!(host.worker_pid().await.is_none());
    let skills = host.skill_registrations().await;
    assert_eq!(skills.len(), 1, "{skills:?}");
    assert_eq!(skills[0].qualified_name, "demo-plugin:digest");
    assert_eq!(skills[0].description, "Build a digest");
    let servers = host.mcp_server_registrations().await;
    let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["local", "remote"], "{servers:?}");
    assert_eq!(servers[0].config["trust"], "untrusted");
    assert_eq!(servers[0].config["timeout"].as_f64(), Some(30.0));
    assert_eq!(servers[1].config["strict_redirect_headers"], true);
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("mcp:escape")),
        "{:?}",
        host.diagnostics()
    );
    host.shutdown().await;
}

#[tokio::test]
async fn plugin_tool_contract_closed_schema_result_cap_and_deadline_floor() {
    let config = host_config(&["contract"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "contract",
        "name: contract\nversion: 1.0.0\ndescription: contract\n",
        r#"
import json

def register(ctx):
    calls = {"count": 0}
    def closed(args):
        calls["count"] += 1
        return json.dumps({"count": calls["count"], "text": args.get("text", "")})
    ctx.register_tool(
        name="closed_tool",
        toolset="contract",
        schema={
            "name": "closed_tool",
            "description": "closed",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "additionalProperties": False,
            },
        },
        handler=closed,
        effect="read_only",
        max_result_size_chars=300,
        deadline_floor=7.5,
    )
    ctx.register_tool(
        name="big_tool",
        toolset="contract",
        schema={"name": "big_tool", "description": "big",
                "parameters": {"type": "object", "properties": {"text": {"type": "string"}}}},
        handler=lambda args: "1234567890abcdef",
        effect="read_only",
        max_result_size_chars=10,
    )
    ctx.register_tool(
        name="deadline_tool",
        toolset="contract",
        schema={"name": "deadline_tool", "description": "deadline",
                "parameters": {"type": "object", "properties": {"slow": {"type": "boolean"}}}},
        handler=lambda args: "ok",
        effect="read_only",
        deadline_floor=lambda args: 2.5 if args.get("slow") else 0,
    )
"#,
    );
    let host = load_host(temp.path(), &config).await;
    let tools = host.plugin_tools().await;
    let closed = tools
        .iter()
        .find(|tool| tool.name() == "closed_tool")
        .unwrap();
    let registration = closed.registration();
    assert_eq!(registration.max_result_size_chars, Some(300));
    assert_eq!(registration.deadline_floor_seconds, Some(7.5));
    assert_eq!(
        closed.deadline_floor(&json!({})).await,
        Some(Duration::from_secs_f64(7.5))
    );

    // Unknown arguments against a closed schema are refused before the handler runs.
    let refused = closed
        .call_for_model(&json!({"text": "x", "extra": true}))
        .await;
    assert!(refused.contains("not a parameter"), "{refused}");
    assert!(refused.contains("closed_tool"), "{refused}");
    let accepted = closed.call_for_model(&json!({"text": "ok"})).await;
    let payload: Value = serde_json::from_str(&accepted).unwrap();
    assert_eq!(payload["count"], 1, "{payload}");

    // Per-tool max_result_size_chars caps the model-facing result.
    let big = tools.iter().find(|tool| tool.name() == "big_tool").unwrap();
    let bounded = big.call_for_model(&json!({})).await;
    assert!(bounded.starts_with("1234567890"), "{bounded}");
    assert!(bounded.contains("[truncated]"), "{bounded}");
    assert!(!bounded.contains("abcdef"), "{bounded}");

    // Callable deadline_floor declarations are evaluated against the call arguments.
    let deadline = tools
        .iter()
        .find(|tool| tool.name() == "deadline_tool")
        .unwrap();
    assert_eq!(deadline.registration().deadline_floor_seconds, None);
    assert_eq!(
        deadline.deadline_floor(&json!({"slow": true})).await,
        Some(Duration::from_secs_f64(2.5))
    );
    assert_eq!(deadline.deadline_floor(&json!({"slow": false})).await, None);
    assert_eq!(
        host.deadline_floor_for_tool("contract", "deadline_tool", &json!({"slow": true}))
            .await
            .unwrap(),
        Some(Duration::from_secs_f64(2.5))
    );
    host.shutdown().await;
}

#[tokio::test]
async fn host_gates_requires_hermes_before_spawning_plugins() {
    let config = host_config(&["future-plugin"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "future-plugin",
        "name: future-plugin\nversion: 1.0.0\ndescription: Future\nrequires_hermes: \">=99.0\"\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(temp.path(), &config).await;
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("requires Hermes '>=99.0'")),
        "{:?}",
        host.diagnostics()
    );
    assert!(hermes_tools::plugins::version_satisfies(
        ">=0.19,<1.0",
        "0.20.0"
    ));
    assert!(!hermes_tools::plugins::version_satisfies(
        ">=0.19,<1.0",
        "2.0.0"
    ));
    assert!(hermes_tools::plugins::version_spec_valid(">=0.19"));
    host.shutdown().await;
}
#[tokio::test]
async fn ctx_locale_registration_and_manifest_locale_pack() {
    let config = host_config(&["localized"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "localized",
        "name: localized\nversion: 1.0.0\ndescription: locale pack\n",
        r#"
from pathlib import Path

def register(ctx):
    ctx.register_locale(
        "pl",
        {"greeting": "Cześć", "nested": {"direct": "tak"}},
        endonym="Polski",
        rtl=False,
    )
    base = Path(__file__).resolve().parent
    ctx.register_locale_dir(
        base / "locales",
        metadata={"pl": {"endonym": "Polski", "rtl": False}},
    )
    # A path outside the plugin tree is rejected by the host with a warning.
    outside = base.parent.parent / "outside.txt"
    ctx.register_locale("pl", str(outside), surface="core")
"#,
    );
    let plugin_dir = temp.path().join("plugins/localized");
    fs::create_dir_all(plugin_dir.join("locales")).unwrap();
    fs::write(
        plugin_dir.join("locales/pl.yaml"),
        "greeting: Cześć z pliku\nnested:\n  key: wartość\n",
    )
    .unwrap();
    fs::write(plugin_dir.join("locales/pl.tui.yaml"), "tui_title: Tytuł\n").unwrap();
    fs::write(plugin_dir.join("locales/xx.yaml"), "- not\n- a mapping\n").unwrap();
    fs::write(
        temp.path().join("outside.txt"),
        "greeting: outside the plugin tree\n",
    )
    .unwrap();

    let host = load_host(temp.path(), &config).await;
    assert_eq!(host.loaded_plugins().await, ["localized"]);
    assert!(
        host.diagnostics()
            .iter()
            .all(|diag| diag.level != DiagnosticLevel::Error),
        "{:?}",
        host.diagnostics()
    );
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("escapes the plugin directory")),
        "{:?}",
        host.diagnostics()
    );
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("xx.yaml")),
        "{:?}",
        host.diagnostics()
    );

    let registrations = host.locale_registrations().await;
    assert_eq!(registrations.len(), 3, "{registrations:?}");
    assert!(
        registrations
            .iter()
            .all(|item| item.plugin_key == "localized")
    );
    assert!(
        registrations
            .iter()
            .all(|item| item.source == "plugin:localized")
    );
    let core = host.locale_messages("pl", "core").await;
    assert_eq!(
        core.get("greeting").map(String::as_str),
        Some("Cześć z pliku")
    );
    assert_eq!(core.get("nested.direct").map(String::as_str), Some("tak"));
    assert_eq!(core.get("nested.key").map(String::as_str), Some("wartość"));
    let tui = host.locale_messages("pl", "tui").await;
    assert_eq!(tui.get("tui_title").map(String::as_str), Some("Tytuł"));
    assert!(host.locale_messages("pl", "desktop").await.is_empty());
    host.shutdown().await;

    // A manifest-only provides_locales pack loads without Python / a worker.
    let config = host_config(&["manifest-pack"]);
    let temp = write_profile(&config);
    let pack = temp.path().join("plugins/manifest-pack");
    fs::create_dir_all(pack.join("locales")).unwrap();
    fs::write(
        pack.join("plugin.yaml"),
        "name: manifest-pack\nversion: 1.0.0\ndescription: language pack\nprovides_locales:\n  - id: de\n    endonym: Deutsch\n    rtl: false\n  - id: fr\n",
    )
    .unwrap();
    fs::write(pack.join("locales/de.yaml"), "greeting: Hallo\n").unwrap();
    let host = load_host(temp.path(), &config).await;
    assert_eq!(host.loaded_plugins().await, ["manifest-pack"]);
    assert!(host.worker_pid().await.is_none());
    let registrations = host.locale_registrations().await;
    assert_eq!(registrations.len(), 1, "{registrations:?}");
    assert_eq!(registrations[0].lang, "de");
    assert_eq!(registrations[0].surface, "core");
    assert_eq!(registrations[0].endonym.as_deref(), Some("Deutsch"));
    assert_eq!(
        host.locale_messages("de", "core")
            .await
            .get("greeting")
            .map(String::as_str),
        Some("Hallo")
    );
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("declares provides_locales \"fr\"")),
        "{:?}",
        host.diagnostics()
    );
    host.shutdown().await;
}
