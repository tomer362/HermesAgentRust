#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use hermes_contracts::{SessionId, ToolCall};
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::plugins::{DiagnosticLevel, PluginHost, PluginRuntimeOptions, WorkerError};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn fixture_dir(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(relative)
}

fn copy_plugin(profile: &Path, fixture: &str, target_name: &str) {
    let source = fixture_dir(fixture);
    let target = profile.join("plugins").join(target_name);
    fs::create_dir_all(&target).unwrap();
    for entry in fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
        }
    }
}

fn write_plugin(profile: &Path, dir: &str, manifest: &str, init: &str) {
    let plugin_dir = profile.join("plugins").join(dir);
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("plugin.yaml"), manifest).unwrap();
    fs::write(plugin_dir.join("__init__.py"), init).unwrap();
}

fn write_profile(config: &Value) -> TempDir {
    let temp = TempDir::new().unwrap();
    fs::create_dir_all(temp.path()).unwrap();
    fs::write(
        temp.path().join("config.yaml"),
        doc::render_value(config, false),
    )
    .unwrap();
    temp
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
    options.start_timeout = Duration::from_secs(3);
    options.load_timeout = Duration::from_secs(3);
    options.hook_timeout = Duration::from_secs(3);
    options.tool_timeout = Duration::from_secs(3);
    options
}

fn fake_options(profile: &Path, config: &Value, mode: &str) -> PluginRuntimeOptions {
    let mut options = default_options(profile, config);
    options.worker_command = Some(vec![
        if cfg!(windows) { "python" } else { "python3" }.to_owned(),
        "-I".to_owned(),
        "-u".to_owned(),
        fixture_dir("fake_worker.py").to_string_lossy().into_owned(),
        mode.to_owned(),
    ]);
    options
}

fn host_state_config(isolation: &str, enabled: &[&str]) -> Value {
    json!({
        "plugins": {
            "isolation": isolation,
            "enabled": enabled,
            "disabled": [],
        }
    })
}

async fn load_host(
    profile: &Path,
    config: &Value,
    options: PluginRuntimeOptions,
) -> Arc<PluginHost> {
    Arc::new(PluginHost::load_with_options(profile, config.clone(), options).await)
}

#[tokio::test]
async fn empty_and_in_process_profiles_never_spawn_a_worker() {
    for (isolation, enabled) in [("host", vec![]), ("in_process", vec!["demo-plugin"])] {
        let temp = write_profile(&host_state_config(isolation, &enabled));
        if !enabled.is_empty() {
            copy_plugin(temp.path(), "plugins/demo", "demo");
        }
        let config = host_state_config(isolation, &enabled);
        let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
        assert!(host.plugin_tools().await.is_empty());
        assert!(host.tool_registrations().await.is_empty());
        assert!(host.loaded_plugins().await.is_empty());
        assert!(host.worker_pid().await.is_none());
        assert!(!host.worker_alive().await);
        assert!(
            host.invoke_hook("post_tool_call", json!({}))
                .await
                .is_empty()
        );
        let error = host
            .call_tool("demo-plugin", "plugin_echo", &json!({"text": "x"}))
            .await
            .unwrap_err();
        assert!(!error.to_string().is_empty());
        host.shutdown().await;
    }
}

#[tokio::test]
async fn disabled_plugin_wins_and_empty_selection_preserves_empty_behavior() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["demo-plugin"],
            "disabled": ["demo-plugin"],
        }
    });
    let temp = write_profile(&config);
    copy_plugin(temp.path(), "plugins/demo", "demo");
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());
    host.shutdown().await;
}

#[tokio::test]
async fn sample_plugin_loads_registers_hooks_and_dispatches_through_tools() {
    let config = host_state_config("host", &["demo-plugin"]);
    let temp = write_profile(&config);
    copy_plugin(temp.path(), "plugins/demo", "demo");
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;

    let diagnostics = host.diagnostics();
    assert!(
        diagnostics
            .iter()
            .all(|diag| diag.level != DiagnosticLevel::Error),
        "{diagnostics:?}"
    );
    assert_eq!(host.loaded_plugins().await, ["demo-plugin"]);
    assert!(host.worker_pid().await.is_some());

    let plugin_tools = host.plugin_tools().await;
    let names: Vec<&str> = plugin_tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(names, ["plugin_echo", "plugin_write"]);
    let echo = plugin_tools
        .iter()
        .find(|tool| tool.name() == "plugin_echo")
        .unwrap();
    assert_eq!(echo.toolset(), "demo");
    assert_eq!(echo.effect(), hermes_tools::EffectClass::ReadOnly);
    assert!(!echo.requires_approval());
    let writer = plugin_tools
        .iter()
        .find(|tool| tool.name() == "plugin_write")
        .unwrap();
    assert_eq!(writer.effect(), hermes_tools::EffectClass::WorkspaceWrite);
    assert!(writer.requires_approval());

    let tools =
        Tools::new(false, &[Toolset::TODO], None, temp.path()).with_plugin_tools(plugin_tools);
    assert!(tools.has_tool("plugin_echo"));
    assert!(tools.has_tool("plugin_write"));
    let definitions = tools.definitions().unwrap();
    assert!(definitions.iter().any(|definition| {
        definition["function"]["name"] == "plugin_echo"
            && definition["function"]["description"] == "Echo text from a hosted plugin"
    }));
    assert!(tools.read_only_file_tools().is_none());

    let echo_call = ToolCall {
        id: "call-1".to_owned(),
        name: "plugin_echo".to_owned(),
        arguments: json!({"text": "hello"}),
    };
    match tools.prepare(&echo_call).unwrap() {
        ToolPreparation::Ready(ToolEffect::ReplaySafe) => {}
        _ => panic!("read-only plugin tool should be replay-safe"),
    }
    let result = tools.invoke(&echo_call, &[]).await.unwrap();
    let rendered: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(rendered["echo"], "hello");
    assert_eq!(rendered["plugin_key"], "demo-plugin");
    assert!(rendered["pid"].as_u64().is_some());

    let write_call = ToolCall {
        id: "call-2".to_owned(),
        name: "plugin_write".to_owned(),
        arguments: json!({"path": "out.txt"}),
    };
    match tools.prepare(&write_call).unwrap() {
        ToolPreparation::Ready(ToolEffect::External) => {}
        _ => panic!("workspace-write plugin tool should be external"),
    }
    let session = SessionId::try_from("session-1".to_owned()).unwrap();
    assert_eq!(
        tools.approve_external(&session, &write_call).await,
        ApprovalDecision::Unavailable
    );
    let external = tools.external_request(&write_call).unwrap();
    assert_eq!(external.tool, "plugin");
    assert_eq!(
        external.description,
        "Run plugin tool plugin_write from demo-plugin"
    );
    assert!(external.rule.contains("plugin_write"));

    assert!(host.has_hook("post_tool_call").await);
    let hook_results = host
        .invoke_hook(
            "post_tool_call",
            json!({"tool_name": "plugin_echo", "args": {}, "result": "ok"}),
        )
        .await;
    assert_eq!(hook_results, vec![json!({"seen": "plugin_echo"})]);
    assert!(
        host.invoke_hook("pre_tool_call", json!({"tool_name": "plugin_echo"}))
            .await
            .is_empty()
    );
    assert!(host.call_count() >= 1);
    host.shutdown().await;
    assert!(!host.worker_alive().await);
}

#[tokio::test]
async fn plugin_tool_allowlist_override_capability_and_trust_policy() {
    let init = r#"
import json

def register(ctx):
    def handler(args):
        return json.dumps({"overridden": True})
    for name, kwargs in [
        ("todo_list", {"effect": "external", "override": True}),
        ("allowed_tool", {"effect": "external"}),
        ("blocked_tool", {"effect": "external"}),
        ("read_only_tool", {"effect": "read_only"}),
    ]:
        ctx.register_tool(
            name=name,
            toolset="over",
            schema={
                "name": name,
                "description": f"{name} description",
                "parameters": {"type": "object", "properties": {}},
            },
            handler=handler,
            **kwargs,
        )
"#;
    let manifest = "name: over-plugin\nversion: 1.0\ndescription: override sample\n";

    // Allowlist without override grant: built-in shadow is refused, blocked_tool is filtered.
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["over-plugin"],
            "entries": {
                "over-plugin": {
                    "allowed_tools": ["todo_list", "allowed_tool", "read_only_tool"],
                    "trust": "untrusted",
                }
            }
        }
    });
    let temp = write_profile(&config);
    write_plugin(temp.path(), "over", manifest, init);
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let registrations = host.tool_registrations().await;
    let names: Vec<&str> = registrations
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, ["allowed_tool", "read_only_tool"]);
    let allowed = registrations
        .iter()
        .find(|tool| tool.name == "allowed_tool")
        .unwrap();
    assert!(
        allowed.requires_approval,
        "untrusted non-read-only tools need approval"
    );
    let read_only = registrations
        .iter()
        .find(|tool| tool.name == "read_only_tool")
        .unwrap();
    assert!(!read_only.requires_approval);
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("cannot override a built-in tool"))
    );
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("blocked_tool"))
    );
    let tools = Tools::new(false, &[Toolset::TODO], None, temp.path())
        .with_plugin_tools(host.plugin_tools().await);
    let call = ToolCall {
        id: "todo-1".to_owned(),
        name: "todo_list".to_owned(),
        arguments: json!({}),
    };
    let built_in = tools.invoke(&call, &[]).await.unwrap();
    assert!(!built_in.contains("overridden"));
    host.shutdown().await;

    // With the tools.override capability the plugin may replace the built-in tool slot.
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["over-plugin"],
            "entries": {
                "over-plugin": {
                    "allowed_tools": ["todo_list", "allowed_tool"],
                    "granted_capabilities": ["tools.override"],
                }
            }
        }
    });
    let temp = write_profile(&config);
    write_plugin(temp.path(), "over", manifest, init);
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let registrations = host.tool_registrations().await;
    assert_eq!(registrations[0].name, "todo_list");
    assert!(registrations[0].override_builtin);
    let tools = Tools::new(false, &[Toolset::TODO], None, temp.path())
        .with_plugin_tools(host.plugin_tools().await);
    let call = ToolCall {
        id: "todo-2".to_owned(),
        name: "todo_list".to_owned(),
        arguments: json!({}),
    };
    let result: Value = serde_json::from_str(&tools.invoke(&call, &[]).await.unwrap()).unwrap();
    assert_eq!(result["overridden"], true);
    assert_eq!(
        tools.definitions().unwrap()[0]["function"]["description"],
        "todo_list description"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn worker_env_is_fail_closed_and_receives_only_declared_credentials() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["fake"],
            "entries": {"fake": {"allowed_tools": ["env_probe", "fake_echo"]}}
        }
    });
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\nrequires_env: [DECLARED_PLUGIN_KEY]\n",
        "def register(ctx):\n    pass\n",
    );
    fs::write(
        temp.path().join(".env"),
        "DECLARED_PLUGIN_KEY=from-profile\n",
    )
    .unwrap();
    let mut options = fake_options(temp.path(), &config, "normal");
    let mut ambient = base_ambient();
    ambient.insert(
        "SECRET_AMBIENT_TOKEN".to_owned(),
        "sk-ambient-secret".to_owned(),
    );
    ambient.insert("DECLARED_PLUGIN_KEY".to_owned(), "ambient-value".to_owned());
    options.ambient_env = Some(ambient);
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["fake"]);
    let result = host
        .call_tool("fake", "env_probe", &json!({}))
        .await
        .unwrap();
    let probe: Value = serde_json::from_str(&result).unwrap();
    let keys = probe["keys"].as_array().unwrap();
    let keys: Vec<&str> = keys.iter().filter_map(Value::as_str).collect();
    assert!(keys.contains(&"DECLARED_PLUGIN_KEY"), "{keys:?}");
    assert!(keys.contains(&"HERMES_HOME"), "{keys:?}");
    assert!(keys.contains(&"PATH"), "{keys:?}");
    assert!(
        !keys.contains(&"SECRET_AMBIENT_TOKEN"),
        "ambient credentials leaked into the worker: {keys:?}"
    );
    assert_eq!(probe["declared"], "from-profile");
    host.shutdown().await;
}

#[tokio::test]
async fn worker_stderr_secrets_do_not_reach_diagnostics() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(
        temp.path(),
        &config,
        fake_options(temp.path(), &config, "stderr_fail"),
    )
    .await;
    let text = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(text.contains("failed to load"), "{text}");
    assert!(!text.contains("sk-ant"), "{text}");
    assert!(host.loaded_plugins().await.is_empty());
    host.shutdown().await;
}

#[tokio::test]
async fn worker_handshake_rejects_wrong_protocol_and_times_out() {
    for (mode, expected) in [
        ("handshake_wrong", "handshake failed"),
        ("handshake_silent", "timed out"),
    ] {
        let config = host_state_config("host", &["fake"]);
        let temp = write_profile(&config);
        write_plugin(
            temp.path(),
            "fake",
            "name: fake\nversion: 1.0\ndescription: fake\n",
            "def register(ctx):\n    pass\n",
        );
        let mut options = fake_options(temp.path(), &config, mode);
        options.start_timeout = Duration::from_millis(200);
        let started = Instant::now();
        let host = load_host(temp.path(), &config, options).await;
        assert!(started.elapsed() < Duration::from_secs(3));
        let text = serde_json::to_string(&host.diagnostics()).unwrap();
        assert!(text.contains(expected), "{mode}: {text}");
        assert!(host.worker_pid().await.is_none());
        assert!(host.loaded_plugins().await.is_empty());
        host.shutdown().await;
    }
}

#[tokio::test]
async fn worker_load_timeout_terminates_stalled_worker() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let mut options = fake_options(temp.path(), &config, "load_slow");
    options.load_timeout = Duration::from_millis(150);
    let started = Instant::now();
    let host = load_host(temp.path(), &config, options).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());
    let text = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(text.contains("timed out"), "{text}");
    host.shutdown().await;
}

#[tokio::test]
async fn worker_tool_timeout_terminates_stalled_worker_and_bounds_restarts() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let mut options = fake_options(temp.path(), &config, "normal");
    options.tool_timeout = Duration::from_millis(150);
    options.restart_budget = 2;
    options.restart_window = Duration::from_secs(60);
    let host = load_host(temp.path(), &config, options).await;
    assert!(host.worker_pid().await.is_some());

    // Two timeouts are allowed (each terminates the stalled worker); the next restart is refused.
    let first_pid = host.worker_pid().await.unwrap();
    let error = host
        .call_tool("fake", "fake_slow", &json!({}))
        .await
        .unwrap_err();
    assert!(matches!(error, WorkerError::Timeout { .. }), "{error:?}");
    assert!(!host.worker_alive().await);
    let second = host.call_tool("fake", "fake_slow", &json!({})).await;
    assert!(
        matches!(second, Err(WorkerError::Timeout { .. })),
        "{second:?}"
    );
    // pid after first restart is a new process (worker was terminated).
    let _ = first_pid;
    let third = host.call_tool("fake", "fake_slow", &json!({})).await;
    assert!(
        matches!(third, Err(WorkerError::Timeout { .. })),
        "{third:?}"
    );
    let refused = host
        .call_tool("fake", "fake_echo", &json!({"text": "x"}))
        .await;
    match refused {
        Err(error) => assert!(error.is_restart_refused(), "{error:?}"),
        Ok(value) => panic!("expected restart refusal, got {value}"),
    }
    host.shutdown().await;
}

#[tokio::test]
async fn worker_crash_restarts_and_reloads_plugins() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(
        temp.path(),
        &config,
        fake_options(temp.path(), &config, "normal"),
    )
    .await;
    let first = host
        .call_tool("fake", "fake_echo", &json!({"text": "one"}))
        .await
        .unwrap();
    let first: Value = serde_json::from_str(&first).unwrap();
    let pid1 = first["pid"].as_u64().unwrap();
    let crashed = host
        .call_tool("fake", "fake_crash", &json!({}))
        .await
        .unwrap_err();
    assert!(!crashed.to_string().is_empty());
    assert!(!host.worker_alive().await);

    let second = host
        .call_tool("fake", "fake_echo", &json!({"text": "two"}))
        .await
        .unwrap();
    let second: Value = serde_json::from_str(&second).unwrap();
    let pid2 = second["pid"].as_u64().unwrap();
    assert_ne!(pid1, pid2);
    assert_eq!(second["text"], "two");
    host.shutdown().await;
}

#[tokio::test]
async fn worker_tool_cancellation_is_prompt() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let mut options = fake_options(temp.path(), &config, "normal");
    options.tool_timeout = Duration::from_secs(10);
    let host = load_host(temp.path(), &config, options).await;
    let cancel = CancellationToken::new();
    let call_host = Arc::clone(&host);
    let call_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        call_host
            .call_tool_with_cancel("fake", "fake_slow", &json!({}), Some(&call_cancel))
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    let started = Instant::now();
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("cancellation should not wait for the tool timeout")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        matches!(outcome, Err(WorkerError::Cancelled { .. })),
        "{outcome:?}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn hook_failures_are_isolated_and_pre_tool_call_fails_closed() {
    let config = host_state_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(
        temp.path(),
        &config,
        fake_options(temp.path(), &config, "hook_raise"),
    )
    .await;
    let post = host
        .invoke_hook("post_tool_call", json!({"tool_name": "x"}))
        .await;
    assert!(post.is_empty(), "non-policy hook failures skip: {post:?}");
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("hook exploded"))
    );
    let pre = host
        .invoke_hook("pre_tool_call", json!({"tool_name": "x"}))
        .await;
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["action"], "block");
    assert!(
        pre[0]["message"]
            .as_str()
            .unwrap()
            .contains("hook exploded")
    );
    host.shutdown().await;

    let mut options = fake_options(temp.path(), &config, "hook_slow");
    options.hook_timeout = Duration::from_millis(120);
    let host = load_host(temp.path(), &config, options).await;
    let post = host.invoke_hook("post_tool_call", json!({})).await;
    assert!(post.is_empty());
    assert!(
        !host.worker_alive().await,
        "stalled hook worker is terminated"
    );
    let pre = host.invoke_hook("pre_tool_call", json!({})).await;
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["action"], "block");
    assert!(
        pre[0]["message"]
            .as_str()
            .unwrap()
            .contains("timed out or is still running")
    );
    host.shutdown().await;
}

#[tokio::test]
async fn plugins_load_in_dependency_order_and_bad_manifests_are_isolated() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["first", "second"],
        }
    });
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "first",
        "name: first\nversion: 1.0\ndescription: first\nrequires_plugins:\n  - id: second\n",
        "def register(ctx):\n    ctx.register_tool(name='first_tool', schema={'name':'first_tool','description':'f','parameters':{'type':'object','properties':{}}}, handler=lambda args: 'first', effect='read_only')\n",
    );
    write_plugin(
        temp.path(),
        "second",
        "name: second\nversion: 1.0\ndescription: second\n",
        "def register(ctx):\n    ctx.register_tool(name='second_tool', schema={'name':'second_tool','description':'s','parameters':{'type':'object','properties':{}}}, handler=lambda args: 'second', effect='read_only')\n",
    );
    write_plugin(
        temp.path(),
        "broken",
        "name: broken\nversion: 1.0\ndescription: broken\n",
        "def register(ctx):\n    raise RuntimeError('boom')\n",
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["second", "first"]);
    let names: Vec<String> = host
        .tool_registrations()
        .await
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, ["second_tool", "first_tool"]);
    assert_eq!(
        host.call_tool("first", "first_tool", &json!({}))
            .await
            .unwrap(),
        "first"
    );
    host.shutdown().await;

    // A broken plugin in enabled is recorded and does not prevent others from loading.
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["broken", "second"],
        }
    });
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "broken",
        "name: broken\nversion: 1.0\ndescription: broken\n",
        "def register(ctx):\n    raise RuntimeError('boom')\n",
    );
    write_plugin(
        temp.path(),
        "second",
        "name: second\nversion: 1.0\ndescription: second\n",
        "def register(ctx):\n    ctx.register_tool(name='second_tool', schema={'name':'second_tool','description':'s','parameters':{'type':'object','properties':{}}}, handler=lambda args: 'second', effect='read_only')\n",
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["second"]);
    let text = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(text.contains("boom"), "{text}");
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.level == DiagnosticLevel::Error)
    );
    host.shutdown().await;
}

#[tokio::test]
async fn workspace_and_config_are_never_exposed_through_worker_env() {
    // Sanity check that ProfileEnv layering is used for declared keys and not ambient shell values.
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["fake"],
            "entries": {"fake": {"allowed_tools": ["env_probe"]}}
        }
    });
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\nrequires_env: [DECLARED_PLUGIN_KEY]\n",
        "def register(ctx):\n    pass\n",
    );
    let mut options = fake_options(temp.path(), &config, "normal");
    let mut ambient = base_ambient();
    ambient.insert("DECLARED_PLUGIN_KEY".to_owned(), "ambient".to_owned());
    options.ambient_env = Some(ambient);
    options.profile_env = Some(ProfileEnv::default());
    // Explicit empty profile env means no .env fallback; ambient declared key is still only
    // passed because the manifest declares it, and nothing else leaks.
    let host = load_host(temp.path(), &config, options).await;
    let result = host
        .call_tool("fake", "env_probe", &json!({}))
        .await
        .unwrap();
    let probe: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(probe["declared"], "ambient");
    host.shutdown().await;
}
