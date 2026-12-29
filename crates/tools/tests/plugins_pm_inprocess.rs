#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_config::document as doc;
#[cfg(unix)]
use hermes_tools::plugins::process_exists;
use hermes_tools::plugins::{
    DiagnosticLevel, InProcessRuntimeStatus, IsolationMode, PluginHost, PluginRuntimeOptions,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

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
    options.start_timeout = Duration::from_secs(3);
    options.load_timeout = Duration::from_secs(3);
    options.hook_timeout = Duration::from_secs(3);
    options.tool_timeout = Duration::from_secs(3);
    options
}

fn fake_options(profile: &Path, config: &Value, args: &[&str]) -> PluginRuntimeOptions {
    let mut options = default_options(profile, config);
    let mut command = vec![
        if cfg!(windows) { "python" } else { "python3" }.to_owned(),
        "-I".to_owned(),
        "-u".to_owned(),
        fixture_dir()
            .join("fake_worker.py")
            .to_string_lossy()
            .into_owned(),
    ];
    command.extend(args.iter().map(|arg| (*arg).to_owned()));
    options.worker_command = Some(command);
    options
}

fn host_config(isolation: &str, enabled: &[&str]) -> Value {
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
async fn object_providers_state_and_builtin_collision_validation() {
    let config = host_config("host", &["painter"]);
    let temp = write_profile(&config);
    let init = r#"
class Painter:
    name = "hostpainter"
    def generate(self, prompt, aspect_ratio="landscape", **kwargs):
        return {"success": True, "image": f"{prompt}:{aspect_ratio}", "kwargs": kwargs}

class Vault:
    name = "hostvault"
    def fetch(self, cfg):
        return {"secrets": {"K": "v"}, "cfg": cfg}

class Shadow:
    name = "openai"
    def generate(self, prompt, **kwargs):
        return {}

def register(ctx):
    ctx.register_image_gen_provider(Painter())
    ctx.register_image_gen_provider(Shadow())
    ctx.register_secret_source(Vault())
    ctx.state.set("count", 1)
    def bump(args):
        value = ctx.state.get("count", 0) + 1
        ctx.state.set("count", value)
        ctx.state.set("nested", {"ok": True})
        ctx.state.delete("nested")
        return {"value": value, "keys": ctx.state.keys()}
    ctx.register_tool(
        name="bump",
        toolset="painter",
        schema={"name": "bump", "description": "bump", "parameters": {"type": "object", "properties": {}}},
        handler=bump,
        effect="read_only",
    )
"#;
    write_plugin(
        temp.path(),
        "painter",
        "name: painter\nversion: 1.0\ndescription: painter\n",
        init,
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(host.loaded_plugins().await, ["painter"]);
    let diagnostics = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(
        diagnostics.contains("shadows a built-in name"),
        "{diagnostics}"
    );

    let registrations = host.object_provider_registrations().await;
    let names: Vec<(&str, &str)> = registrations
        .iter()
        .map(|item| (item.kind.as_str(), item.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [("image_gen", "hostpainter"), ("secret_source", "hostvault")]
    );
    assert!(registrations[0].methods.contains(&"generate".to_owned()));
    assert_eq!(registrations[0].type_name, "Painter");

    let result = host
        .call_object_provider(
            "image_gen",
            "hostpainter",
            "generate",
            vec![json!("cat")],
            json!({"aspect_ratio": "square", "extra": 1}),
        )
        .await
        .unwrap();
    assert_eq!(result["image"], "cat:square");
    assert_eq!(result["kwargs"]["extra"], 1);
    let fetch = host
        .call_object_provider(
            "secret_source",
            "hostvault",
            "fetch",
            vec![json!({"enabled": true})],
            json!({}),
        )
        .await
        .unwrap();
    assert_eq!(fetch["secrets"]["K"], "v");
    let missing_method = host
        .call_object_provider("image_gen", "hostpainter", "missing", vec![], json!({}))
        .await
        .unwrap_err();
    assert!(
        missing_method.to_string().contains("no method"),
        "{missing_method}"
    );

    let result = host.call_tool("painter", "bump", &json!({})).await.unwrap();
    let payload: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(payload["value"], 2, "{payload}");
    assert_eq!(payload["keys"], json!(["count"]), "{payload}");
    assert_eq!(
        host.state_get("painter", "count").await.unwrap(),
        Some(json!(2))
    );
    host.state_set("painter", "hostkey", json!({"a": 1}))
        .await
        .unwrap();
    assert_eq!(
        host.state_get("painter", "hostkey").await.unwrap(),
        Some(json!({"a": 1}))
    );
    assert_eq!(
        host.state_keys("painter").await.unwrap(),
        ["count", "hostkey"]
    );
    let state_path = temp.path().join("plugin-data/painter/state.json");
    assert!(state_path.is_file());
    let stored: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(stored["count"], 2);
    host.shutdown().await;
}

#[tokio::test]
async fn ctx_events_round_trip_between_host_and_worker() {
    let config = host_config("host", &["events"]);
    let temp = write_profile(&config);
    let init = r#"
def register(ctx):
    def on_ping(**kwargs):
        ctx.state.set("pinged", kwargs.get("value", 0))
    ctx.subscribe("events:ping", on_ping)
    def emit(args):
        return {"scheduled": ctx.emit("ping", {"value": 9})}
    ctx.register_tool(
        name="fire",
        toolset="events",
        schema={"name": "fire", "description": "fire", "parameters": {"type": "object", "properties": {}}},
        handler=emit,
        effect="read_only",
    )
"#;
    write_plugin(
        temp.path(),
        "events",
        "name: events\nversion: 1.0\ndescription: events\n",
        init,
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(
        host.emit_event("events:ping", json!({"value": 7}))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        host.state_get("events", "pinged").await.unwrap(),
        Some(json!(7))
    );
    let result = host.call_tool("events", "fire", &json!({})).await.unwrap();
    let payload: Value = serde_json::from_str(&result).unwrap();
    assert_eq!(payload["scheduled"], 1, "{payload}");
    assert_eq!(
        host.state_get("events", "pinged").await.unwrap(),
        Some(json!(9))
    );
    host.shutdown().await;
}

#[tokio::test]
async fn explicit_in_process_request_fails_closed_without_running_plugin_code() {
    let config = json!({
        "plugins": {
            "isolation": "in_process",
            "enabled": ["demo"],
            "in_process": {"enabled": true},
        }
    });
    let temp = write_profile(&config);
    let marker = temp.path().join("executed.txt");
    let init = format!(
        "from pathlib import Path\nPath({:?}).write_text('ran')\ndef register(ctx):\n    pass\n",
        marker.to_string_lossy()
    );
    write_plugin(
        temp.path(),
        "demo",
        "name: demo\nversion: 1.0\ndescription: demo\n",
        &init,
    );
    let options = default_options(temp.path(), &config);
    assert_eq!(options.isolation, IsolationMode::InProcess);
    let host = load_host(temp.path(), &config, options).await;
    assert!(matches!(
        host.in_process_status(),
        InProcessRuntimeStatus::Unsupported { .. }
    ));
    assert!(
        !marker.exists(),
        "in-process refusal must not execute plugin code"
    );
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());
    let diagnostics = serde_json::to_string(&host.diagnostics()).unwrap();
    assert!(diagnostics.contains("Refused 1 plugin(s)"), "{diagnostics}");
    assert!(
        diagnostics.contains("plugins.isolation: host"),
        "{diagnostics}"
    );
    assert!(
        host.diagnostics()
            .iter()
            .any(|diag| diag.level == DiagnosticLevel::Error)
    );
    host.shutdown().await;
}

#[tokio::test]
async fn zero_timeout_disables_deadline_for_load_and_hooks() {
    let config = host_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let mut options = fake_options(temp.path(), &config, &["load_delayed"]);
    options.load_timeout = Duration::from_millis(50);
    options.load_timeout_disabled = true;
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["fake"]);
    host.shutdown().await;

    let mut options = fake_options(temp.path(), &config, &["hook_delayed"]);
    options.hook_timeout = Duration::from_millis(50);
    options.hook_timeout_disabled = true;
    let host = load_host(temp.path(), &config, options).await;
    let started = Instant::now();
    let results = host.invoke_hook("post_tool_call", json!({})).await;
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert_eq!(results, vec![json!({"delayed": true})]);
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn worker_timeout_reaps_process_group_descendants() {
    let config = host_config("host", &["fake"]);
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "fake",
        "name: fake\nversion: 1.0\ndescription: fake\n",
        "def register(ctx):\n    pass\n",
    );
    let pid_file = temp.path().join("child.pid");
    let pid_file_arg = pid_file.to_string_lossy().into_owned();
    let mut options = fake_options(
        temp.path(),
        &config,
        &["load_slow_child", pid_file_arg.as_str()],
    );
    options.load_timeout = Duration::from_millis(250);
    let host = load_host(temp.path(), &config, options).await;
    assert!(host.loaded_plugins().await.is_empty());
    assert!(host.worker_pid().await.is_none());

    let deadline = Instant::now() + Duration::from_secs(3);
    let child_pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "fake worker never wrote child pid"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_ne!(child_pid, 0);
    let deadline = Instant::now() + Duration::from_secs(3);
    while process_exists(child_pid) {
        assert!(
            Instant::now() < deadline,
            "descendant process {child_pid} survived worker timeout cleanup"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    host.shutdown().await;
}
