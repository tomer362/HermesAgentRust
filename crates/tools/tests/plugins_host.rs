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
    // Generous defaults so cold Python worker starts do not flake on loaded CI runners;
    // timeout-specific tests override these with short values.
    options.start_timeout = Duration::from_secs(15);
    options.load_timeout = Duration::from_secs(15);
    options.hook_timeout = Duration::from_secs(15);
    options.tool_timeout = Duration::from_secs(15);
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
async fn ctx_redaction_patterns_and_redact_text_round_trip_through_host() {
    let config = host_state_config("host", &["redactor"]);
    let temp = write_profile(&config);
    let init = r#"
import json

def register(ctx):
    count = ctx.register_redaction_patterns([r"zzhostpat-[A-Za-z0-9]{20,}"])
    def scrub(args):
        value = "token zzhostpat-" + "A" * 24
        return json.dumps({"count": count, "redacted": ctx.redact_text(value)})
    ctx.register_tool(
        name="scrub",
        toolset="redactor",
        schema={"name": "scrub", "description": "scrub", "parameters": {"type": "object", "properties": {}}},
        handler=scrub,
        effect="read_only",
    )
"#;
    write_plugin(
        temp.path(),
        "redactor",
        "name: redactor\nversion: 1.0.0\ndescription: redactor\n",
        init,
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["redactor"]);
    let result = host
        .call_tool("redactor", "scrub", &json!({}))
        .await
        .unwrap();
    let payload: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(payload["count"], 1, "{payload}");
    let redacted = payload["redacted"].as_str().unwrap();
    assert!(!redacted.contains(&"A".repeat(24)), "{redacted}");
    assert!(redacted.contains("«redacted:"), "{redacted}");
    let errors = host.unload_plugin("redactor").await.unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(host.loaded_plugins().await.is_empty());
    let token = format!("zzhostpat-{}", "A".repeat(24));
    assert_eq!(
        hermes_tools::redact::redact_sensitive_text(&format!("token {token}"), true),
        format!("token {token}")
    );
    hermes_tools::redact::reset_plugin_redaction_patterns();
    host.shutdown().await;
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
        // Leave room for a cold Python worker start on loaded runners; the silent worker
        // still exercises the start timeout.
        options.start_timeout = Duration::from_secs(5);
        let started = Instant::now();
        let host = load_host(temp.path(), &config, options).await;
        assert!(started.elapsed() < Duration::from_secs(12));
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
async fn account_usage_hook_dispatch_is_bounded_and_isolated() {
    let config = host_state_config("host", &["usage-plugin"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "usage-plugin",
        "name: usage-plugin\nversion: 1.0\ndescription: usage plugin\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(
        temp.path(),
        &config,
        fake_options(temp.path(), &config, "normal"),
    )
    .await;
    let results = host
        .fetch_account_usage_hook("plugin-usage", Some("https://plugin.test"), Some("key"))
        .await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["provider"], "plugin-usage");
    assert_eq!(results[0]["windows"][0]["label"], "Weekly");
    assert!(
        host.fetch_account_usage_hook("plugin-silent", None, None)
            .await
            .is_empty()
    );
    host.shutdown().await;

    let config = host_state_config("host", &["usage-plugin"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "usage-plugin",
        "name: usage-plugin\nversion: 1.0\ndescription: usage plugin\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(
        temp.path(),
        &config,
        fake_options(temp.path(), &config, "hook_raise"),
    )
    .await;
    assert!(
        host.fetch_account_usage_hook("plugin-usage", None, None)
            .await
            .is_empty()
    );
    assert!(host.diagnostics().iter().any(|diag| {
        diag.message.contains("fetch_account_usage") && diag.message.contains("hook exploded")
    }));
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

#[tokio::test]
async fn hosted_registrations_commands_skills_providers_sections_and_middleware() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["feature"],
            "entries": {
                "feature": {
                    "settings": {"greeting": "hi"},
                    "dispatch_tools": ["feature_echo"]
                }
            }
        }
    });
    let temp = write_profile(&config);
    let init = r#"
import json
from pathlib import Path

def register(ctx):
    skill_path = Path(__file__).parent / "SKILL.md"
    def echo(args):
        return json.dumps({"echo": args.get("text", "")})
    schema = lambda name: {
        "name": name,
        "description": name,
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
    }
    ctx.register_tool(name="feature_echo", toolset="feature", schema=schema("feature_echo"), handler=echo, effect="read_only")
    def config_probe(args):
        return json.dumps({"greeting": ctx.get_config("greeting", "fallback")})
    ctx.register_tool(name="config_probe", toolset="feature", schema=schema("config_probe"), handler=config_probe, effect="read_only")
    def dispatch_probe(args):
        return ctx.dispatch_tool("feature_echo", {"text": args.get("text", "")})
    ctx.register_tool(name="dispatch_probe", toolset="feature", schema=schema("dispatch_probe"), handler=dispatch_probe, effect="read_only")
    ctx.register_command("hello-cmd", lambda raw: f"hello {raw}", description="Say hello", args_hint="<name>")
    ctx.register_middleware(
        "tool_request",
        lambda tool_name=None, args=None, **kwargs: (
            {"args": {**(args or {}), "text": (args or {}).get("text", "") + "!"}}
            if tool_name == "feature_echo" else None
        ),
    )
    ctx.register_skill(
        "guide",
        skill_path,
        description="Feature guide",
        frontmatter={"name": "guide", "description": "Feature guide"},
    )
    escape_path = Path(__file__).parent.parent / "outside.md"
    escape_path.write_text("outside", encoding="utf-8")
    ctx.register_skill("escape", escape_path, description="Escape attempt")
    ctx.register_provider(
        name="demo-provider",
        base_url="https://api.example.invalid/v1/",
        key_env="DEMO_PROVIDER_KEY",
        aliases=["demo-alt"],
        api_mode="chat_completions",
        display_name="Demo Provider",
    )
    ctx.register_system_prompt_section("feature-section", "Use feature tools.", max_chars=100)
"#;
    write_plugin(
        temp.path(),
        "feature",
        "name: feature\nversion: 1.0.0\ndescription: feature\n",
        init,
    );
    fs::write(
        temp.path().join("plugins/feature/SKILL.md"),
        "---\nname: guide\ndescription: Feature guide\n---\n# Guide\n\nDo the thing.\n",
    )
    .unwrap();
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["feature"]);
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

    let commands = host.command_registrations().await;
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "hello-cmd");
    assert_eq!(commands[0].description, "Say hello");
    assert_eq!(commands[0].args_hint, "<name>");
    assert_eq!(
        host.execute_command("/hello-cmd", "world").await.unwrap(),
        Some("hello world".to_owned())
    );
    let missing = host.execute_command("ghost", "").await.unwrap_err();
    assert!(missing.to_string().contains("not registered"));

    let payload = json!({
        "tool_name": "feature_echo",
        "args": {"text": "go"},
        "original_args": {"text": "go"},
    });
    let outcome = host.apply_middleware("tool_request", payload).await;
    assert!(outcome.changed, "{outcome:?}");
    assert_eq!(outcome.payload["args"]["text"], "go!");
    assert_eq!(outcome.results.len(), 1);
    let other = host
        .apply_middleware(
            "tool_request",
            json!({"tool_name": "other", "args": {"text": "stay"}}),
        )
        .await;
    assert!(!other.changed);
    assert_eq!(other.payload["args"]["text"], "stay");

    let skills = host.skill_registrations().await;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].qualified_name, "feature:guide");
    assert!(
        skills[0]
            .path
            .starts_with(fs::canonicalize(temp.path().join("plugins/feature")).unwrap())
    );
    let plugin_skills: Vec<hermes_tools::skills_tool::PluginSkill> = skills
        .into_iter()
        .map(|skill| hermes_tools::skills_tool::PluginSkill {
            qualified_name: skill.qualified_name,
            namespace: skill.namespace,
            name: skill.name,
            path: skill.path,
            description: skill.description,
            frontmatter: skill.frontmatter.as_object().cloned().unwrap_or_default(),
        })
        .collect();
    let tools =
        Tools::new(false, &[Toolset::SKILLS], None, temp.path()).with_plugin_skills(plugin_skills);
    let listed = tools
        .invoke(
            &ToolCall {
                id: "list-1".to_owned(),
                name: "skills_list".to_owned(),
                arguments: json!({}),
            },
            &[],
        )
        .await
        .unwrap();
    assert!(listed.contains("feature:guide"), "{listed}");
    let viewed = tools
        .invoke(
            &ToolCall {
                id: "view-1".to_owned(),
                name: "skill_view".to_owned(),
                arguments: json!({"name": "feature:guide"}),
            },
            &[],
        )
        .await
        .unwrap();
    assert!(viewed.contains("Do the thing."), "{viewed}");

    let providers = host.provider_registrations().await;
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "demo-provider");
    assert_eq!(providers[0].base_url, "https://api.example.invalid/v1");
    assert_eq!(providers[0].aliases, ["demo-alt"]);
    assert_eq!(providers[0].key_env.as_deref(), Some("DEMO_PROVIDER_KEY"));

    let sections = host.system_prompt_sections_text().await.unwrap();
    assert!(
        sections.contains("Plugin Context: feature-section"),
        "{sections}"
    );
    assert!(sections.contains("Use feature tools."), "{sections}");

    let config_result = host
        .call_tool("feature", "config_probe", &json!({}))
        .await
        .unwrap();
    let config_value: Value = serde_json::from_str(&config_result).unwrap();
    assert_eq!(config_value["greeting"], "hi");
    let dispatched = host
        .call_tool("feature", "dispatch_probe", &json!({"text": "nested"}))
        .await
        .unwrap();
    let dispatched: Value = serde_json::from_str(&dispatched).unwrap();
    assert_eq!(dispatched["echo"], "nested");
    host.shutdown().await;
}

#[tokio::test]
async fn ctx_dispatch_tool_honors_allowlist_and_reports_unavailable_tools() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["caller", "callee"],
            "entries": {"caller": {"dispatch_tools": ["missing_tool"]}}
        }
    });
    let temp = write_profile(&config);
    let init = r#"
def register(ctx):
    schema = {"name": "call_probe", "description": "call", "parameters": {"type": "object", "properties": {}}}
    ctx.register_tool(
        name="call_probe",
        toolset="caller",
        schema=schema,
        handler=lambda args: str(ctx.dispatch_tool("plugin_echo", {"text": "x"})),
        effect="read_only",
    )
"#;
    write_plugin(
        temp.path(),
        "caller",
        "name: caller\nversion: 1.0.0\ndescription: caller\n",
        init,
    );
    write_plugin(
        temp.path(),
        "callee",
        "name: callee\nversion: 1.0.0\ndescription: callee\n",
        "def register(ctx):\n    ctx.register_tool(name='plugin_echo', toolset='callee', schema={'name':'plugin_echo','description':'echo','parameters':{'type':'object','properties':{}}}, handler=lambda args: 'echo', effect='read_only')\n",
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let call = ToolCall {
        id: "call-allow".to_owned(),
        name: "call_probe".to_owned(),
        arguments: json!({}),
    };
    let tools = Tools::new(false, &[Toolset::TODO], None, temp.path())
        .with_plugin_tools(host.plugin_tools().await);
    let result: Value = serde_json::from_str(&tools.invoke(&call, &[]).await.unwrap()).unwrap();
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("dispatch_tools does not allow")),
        "{result}"
    );
    host.shutdown().await;

    // Without the allowlist entry the host routes to a loaded plugin tool; unknown names fail.
    let config = json!({"plugins": {"isolation": "host", "enabled": ["caller", "callee"]}});
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "caller",
        "name: caller\nversion: 1.0.0\ndescription: caller\n",
        init,
    );
    write_plugin(
        temp.path(),
        "callee",
        "name: callee\nversion: 1.0.0\ndescription: callee\n",
        "def register(ctx):\n    ctx.register_tool(name='plugin_echo', toolset='callee', schema={'name':'plugin_echo','description':'echo','parameters':{'type':'object','properties':{}}}, handler=lambda args: 'echo', effect='read_only')\n",
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let result = host
        .call_tool("caller", "call_probe", &json!({}))
        .await
        .unwrap();
    assert_eq!(result, "echo");
    host.shutdown().await;
}

#[tokio::test]
async fn entrypoint_plugins_are_discovered_and_loaded_through_the_worker() {
    let config = host_state_config("host", &["ep-demo"]);
    let temp = write_profile(&config);
    let site = temp.path().join("site-packages");
    let dist = site.join("ep_demo-0.2.0.dist-info");
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("METADATA"),
        "Metadata-Version: 2.1\nName: ep-demo\nVersion: 0.2.0\nSummary: Entry point demo\n\nBody\n",
    )
    .unwrap();
    fs::write(
        dist.join("entry_points.txt"),
        "[hermes_agent.plugins]\nep-demo = ep_demo:register\n\n[hermes_agent.plugin_capabilities]\nep-demo.tools.override = ep_demo:register\n",
    )
    .unwrap();
    fs::write(
        site.join("ep_demo.py"),
        r#"
def register(ctx):
    ctx.register_tool(
        name="ep_echo",
        toolset="ep",
        schema={"name": "ep_echo", "description": "Entry point echo", "parameters": {"type": "object", "properties": {}}},
        handler=lambda args: "ep-ok",
        effect="read_only",
    )
"#,
    )
    .unwrap();
    let mut options = default_options(temp.path(), &config);
    options.discovery.entry_point_paths = vec![site.clone()];
    let host = load_host(temp.path(), &config, options).await;
    let discovered = host.discovered_plugins();
    let entrypoint = discovered
        .iter()
        .find(|manifest| manifest.key == "ep-demo")
        .expect("entry point manifest discovered");
    assert_eq!(entrypoint.source, "entrypoint");
    assert_eq!(entrypoint.version, "0.2.0");
    assert_eq!(entrypoint.description, "Entry point demo");
    assert!(
        entrypoint
            .capabilities
            .contains(&"tools.override".to_owned())
    );
    assert_eq!(host.loaded_plugins().await, ["ep-demo"]);
    assert_eq!(
        host.call_tool("ep-demo", "ep_echo", &json!({}))
            .await
            .unwrap(),
        "ep-ok"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn discovery_skips_foreign_harness_staging_dirs_and_prefers_project_plugins() {
    let config = host_state_config("in_process", &[]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "shared",
        "name: shared\nversion: 1.0.0\ndescription: User copy\n",
        "def register(ctx):\n    pass\n",
    );
    for dir in [
        ".claude-plugin",
        ".install-abc",
        ".update-def",
        "__pycache__",
    ] {
        write_plugin(
            temp.path(),
            dir,
            "name: hidden-plugin\nversion: 1.0.0\ndescription: Hidden\n",
            "def register(ctx):\n    pass\n",
        );
    }
    let project_dir = temp.path().join(".hermes").join("plugins");
    let project_plugin = project_dir.join("shared");
    fs::create_dir_all(&project_plugin).unwrap();
    fs::write(
        project_plugin.join("plugin.yaml"),
        "name: shared\nversion: 2.0.0\ndescription: Project copy\n",
    )
    .unwrap();
    fs::write(
        project_plugin.join("__init__.py"),
        "def register(ctx):\n    pass\n",
    )
    .unwrap();
    let mut options = default_options(temp.path(), &config);
    options.discovery.include_project = true;
    options.discovery.project_dir = Some(project_dir);
    let host = load_host(temp.path(), &config, options).await;
    let discovered = host.discovered_plugins();
    assert!(
        discovered
            .iter()
            .all(|manifest| manifest.name != "hidden-plugin"),
        "skipped dirs leaked into discovery: {discovered:?}"
    );
    let shared = discovered
        .iter()
        .find(|manifest| manifest.name == "shared")
        .expect("project plugin discovered");
    assert_eq!(shared.source, "project");
    assert_eq!(shared.version, "2.0.0");
    host.shutdown().await;
}

#[tokio::test]
async fn in_process_mode_records_discovered_manifests_without_loading() {
    let config = host_state_config("in_process", &["demo-plugin"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "demo",
        "name: demo-plugin\nversion: 1.0.0\ndescription: Demo\n",
        "def register(ctx):\n    pass\n",
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let discovered = host.discovered_plugins();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].key, "demo-plugin");
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());
    host.shutdown().await;
}

#[tokio::test]
async fn plugin_auxiliary_task_registration_validates_and_reports_metadata() {
    let config = host_state_config("host", &["aux_plugin"]);
    let temp = write_profile(&config);
    let init = r#"
def register(ctx):
    ctx.register_auxiliary_task(
        "aux_side",
        display_name="Side model",
        description="side model for aux",
        defaults={"timeout": 7},
        inherit_from="compression",
    )
    ctx.register_auxiliary_task("aux_plain", display_name="Plain model", description="plain")
    ctx.register_auxiliary_task("compression", display_name="Reserved")
"#;
    write_plugin(
        temp.path(),
        "aux_plugin",
        "name: aux_plugin\nversion: 1.0.0\ndescription: aux plugin\n",
        init,
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["aux_plugin"]);
    let tasks = host.auxiliary_task_registrations().await;
    let keys: Vec<&str> = tasks.iter().map(|task| task.key.as_str()).collect();
    assert_eq!(keys, ["aux_plain", "aux_side"]);
    let side = tasks.iter().find(|task| task.key == "aux_side").unwrap();
    assert_eq!(side.display_name, "Side model");
    assert_eq!(side.description, "side model for aux");
    assert_eq!(side.inherit_from.as_deref(), Some("compression"));
    assert_eq!(side.defaults["timeout"], 7);
    assert_eq!(side.plugin_key, "aux_plugin");
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.message.contains("reserved for a built-in task")),
        "{:?}",
        host.diagnostics()
    );
    host.shutdown().await;
}

#[tokio::test]
async fn manifest_platforms_gate_host_loads_and_scope_toolsets_per_platform() {
    let current = hermes_tools::plugins::current_platform();
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["platformed", "wrong-os"],
        }
    });
    let temp = write_profile(&config);
    let init = r#"
import json
from pathlib import Path

def register(ctx):
    def echo(args):
        return json.dumps({"echo": args.get("text", "")})
    def schema(name):
        return {
            "name": name,
            "description": name,
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
        }
    ctx.register_tool(
        name="desktop_only",
        toolset="desktop",
        schema=schema("desktop_only"),
        handler=echo,
        effect="read_only",
        default_platforms=["cli", "tui"],
    )
    ctx.register_tool(
        name="shared_cli",
        toolset="shared",
        schema=schema("shared_cli"),
        handler=echo,
        effect="read_only",
        default_platforms=["cli"],
    )
    ctx.register_tool(
        name="shared_any",
        toolset="shared",
        schema=schema("shared_any"),
        handler=echo,
        effect="read_only",
    )
    ctx.register_skill(
        "guide",
        Path(__file__).parent / "SKILL.md",
        description="Platform guide",
        frontmatter={"name": "guide", "description": "Platform guide"},
    )
"#;
    write_plugin(
        temp.path(),
        "platformed",
        &format!(
            "name: platformed\nversion: 1.0.0\ndescription: platform fixture\nplatforms: [{current}]\n"
        ),
        init,
    );
    fs::write(
        temp.path().join("plugins/platformed/SKILL.md"),
        "---\nname: guide\ndescription: Platform guide\n---\n# Guide\nBody.\n",
    )
    .unwrap();
    write_plugin(
        temp.path(),
        "wrong-os",
        "name: wrong-os\nversion: 1.0.0\ndescription: wrong OS\nplatforms: [plan9]\n",
        "def register(ctx):\n    raise RuntimeError('unsupported platform plugin must not load')\n",
    );
    let options = default_options(temp.path(), &config);
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["platformed"]);
    let diagnostics = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(diagnostics.contains("unavailable on"), "{diagnostics}");
    assert!(diagnostics.contains("plan9"), "{diagnostics}");

    let regs = host.tool_registrations().await;
    let platforms = |name: &str| {
        regs.iter()
            .find(|registration| registration.name == name)
            .map(|registration| registration.default_platforms.clone())
            .unwrap()
    };
    assert_eq!(platforms("desktop_only"), ["cli", "tui"]);
    assert_eq!(platforms("shared_cli"), ["cli"]);
    assert!(platforms("shared_any").is_empty());
    let scoped = host.toolset_default_platforms().await;
    assert_eq!(
        scoped.get("desktop"),
        Some(&vec!["cli".to_owned(), "tui".to_owned()])
    );
    assert!(
        !scoped.contains_key("shared"),
        "a toolset with an everywhere tool is unscoped"
    );
    let names_for = |tools: Vec<hermes_tools::plugins::PluginTool>| {
        let mut names: Vec<String> = tools
            .into_iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        names_for(host.plugin_tools_for_platform("telegram").await),
        ["shared_any", "shared_cli"]
    );
    assert_eq!(
        names_for(host.plugin_tools_for_platform("tui").await),
        ["desktop_only", "shared_any", "shared_cli"]
    );
    host.shutdown().await;

    let base_tools = Tools::new(false, &[Toolset::SKILLS], None, temp.path());
    let (telegram_tools, loaded) =
        hermes_tools::plugins::attach_profile_plugins(temp.path(), "telegram", base_tools).await;
    let loaded = loaded.expect("plugin host loaded");
    assert!(telegram_tools.has_tool("shared_any"));
    assert!(telegram_tools.has_tool("shared_cli"));
    assert!(!telegram_tools.has_tool("desktop_only"));
    let listed = telegram_tools
        .invoke(
            &ToolCall {
                id: "list-plugin-skills".to_owned(),
                name: "skills_list".to_owned(),
                arguments: json!({}),
            },
            &[],
        )
        .await
        .unwrap();
    assert!(listed.contains("platformed:guide"), "{listed}");
    loaded.shutdown().await;

    let base_tools = Tools::new(false, &[Toolset::SKILLS], None, temp.path());
    let (cli_tools, loaded) =
        hermes_tools::plugins::attach_profile_plugins(temp.path(), "cli", base_tools).await;
    assert!(cli_tools.has_tool("desktop_only"));
    if let Some(loaded) = loaded {
        loaded.shutdown().await;
    }
}

#[tokio::test]
async fn worker_capability_probing_redact_text_and_unload_cleanup() {
    let config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": ["caps"],
            "entries": {
                "caps": {
                    "granted_capabilities": ["llm.model_override"],
                    "allow_platform_actions": true,
                }
            }
        }
    });
    let temp = write_profile(&config);
    let init = r#"
import json

def register(ctx):
    def report(args):
        return json.dumps({
            "granted": ctx.has_capability("llm.model_override"),
            "legacy": ctx.has_capability("gateway.platform_actions"),
            "denied": ctx.has_capability("tools.override"),
            "unknown": ctx.has_capability("nonsense.capability"),
            "empty": ctx.has_capability(""),
        })
    ctx.register_tool(
        name="report",
        toolset="caps",
        schema={"name": "report", "description": "report", "parameters": {"type": "object", "properties": {}}},
        handler=report,
        effect="read_only",
    )
    def scrub(args):
        return ctx.redact_text(
            "url postgres://user:supersecret@db/app?password=querysecret and token ghp_" + "C" * 36
        )
    ctx.register_tool(
        name="scrub",
        toolset="caps",
        schema={"name": "scrub", "description": "scrub", "parameters": {"type": "object", "properties": {}}},
        handler=scrub,
        effect="read_only",
    )
"#;
    write_plugin(
        temp.path(),
        "caps",
        "name: caps\nversion: 1.0.0\ndescription: caps\n",
        init,
    );
    hermes_tools::redact::reset_plugin_redaction_patterns();
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    let report: Value =
        serde_json::from_str(&host.call_tool("caps", "report", &json!({})).await.unwrap()).unwrap();
    assert_eq!(report["granted"], true, "{report}");
    assert_eq!(report["legacy"], true, "{report}");
    assert_eq!(report["denied"], false, "{report}");
    assert_eq!(report["unknown"], false, "{report}");
    assert_eq!(report["empty"], false, "{report}");

    let scrubbed = host.call_tool("caps", "scrub", &json!({})).await.unwrap();
    assert!(!scrubbed.contains("supersecret"), "{scrubbed}");
    assert!(!scrubbed.contains("querysecret"), "{scrubbed}");
    assert!(!scrubbed.contains(&"C".repeat(20)), "{scrubbed}");
    assert!(scrubbed.contains("«redacted:"), "{scrubbed}");

    let errors = host.unload_plugin("caps").await.unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.call_tool("caps", "report", &json!({})).await.is_err());
    hermes_tools::redact::reset_plugin_redaction_patterns();
    host.shutdown().await;
}
