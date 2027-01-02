#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_config::document as doc;
use hermes_tools::plugins::{
    PluginHost, PluginLlmBackend, PluginLlmCall, PluginLlmResponse, PluginLlmUsage,
    PluginRuntimeOptions,
};
use hermes_tools::{
    ImageGenRequest, MediaProviderRegistry, SttRequest, TtsRequest, VideoGenRequest,
};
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
    // Generous defaults so cold Python worker starts do not flake on loaded CI runners;
    // timeout-specific tests override these with short values.
    options.start_timeout = Duration::from_secs(15);
    options.load_timeout = Duration::from_secs(15);
    options.hook_timeout = Duration::from_secs(15);
    options.tool_timeout = Duration::from_secs(15);
    options
}

fn host_config(enabled: &[&str], extra: Value) -> Value {
    let mut config = json!({
        "plugins": {
            "isolation": "host",
            "enabled": enabled,
            "disabled": [],
        }
    });
    if let (Some(target), Some(extra)) = (config.get_mut("plugins"), extra.as_object()) {
        for (key, value) in extra {
            target[key] = value.clone();
        }
    }
    config
}

async fn load_host(
    profile: &Path,
    config: &Value,
    options: PluginRuntimeOptions,
) -> Arc<PluginHost> {
    Arc::new(PluginHost::load_with_options(profile, config.clone(), options).await)
}

#[tokio::test]
async fn ctx_config_round_trip_validation_persistence_and_fail_closed_parse() {
    let config = host_config(&["cfg"], json!({}));
    let temp = write_profile(&config);
    let init = r#"
import json

def register(ctx):
    def probe(args):
        return json.dumps({
            "endpoint": ctx.get_config("endpoint", "unset"),
            "retry": ctx.get_config("retry.policy", None),
            "legacy": ctx.get_config("legacy_only", None),
        })
    def update(args):
        ctx.set_config("endpoint", "https://written.example")
        ctx.set_config("retry.policy", {"attempts": 4, "enabled": True})
        try:
            ctx.set_config("security.approval_mode", "always")
            rejected = False
        except ValueError as exc:
            rejected = "plugin-relative" in str(exc)
        try:
            ctx.get_config("../plugins.entries.other.settings.token")
            read_rejected = False
        except ValueError:
            read_rejected = True
        return json.dumps({"rejected": rejected, "read_rejected": read_rejected})
    ctx.register_tool(
        name="probe",
        toolset="cfg",
        schema={"name": "probe", "description": "probe", "parameters": {"type": "object", "properties": {}}},
        handler=probe,
        effect="read_only",
    )
    ctx.register_tool(
        name="update",
        toolset="cfg",
        schema={"name": "update", "description": "update", "parameters": {"type": "object", "properties": {}}},
        handler=update,
        effect="workspace_write",
    )
"#;
    write_plugin(
        temp.path(),
        "cfg",
        "name: cfg\nversion: 1.0\ndescription: cfg\n",
        init,
    );
    let options = default_options(temp.path(), &config);
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["cfg"]);

    let before: Value =
        serde_json::from_str(&host.call_tool("cfg", "probe", &json!({})).await.unwrap()).unwrap();
    assert_eq!(before["endpoint"], "unset", "{before}");

    let updated: Value =
        serde_json::from_str(&host.call_tool("cfg", "update", &json!({})).await.unwrap()).unwrap();
    assert_eq!(updated["rejected"], true, "{updated}");
    assert_eq!(updated["read_rejected"], true, "{updated}");

    let after: Value =
        serde_json::from_str(&host.call_tool("cfg", "probe", &json!({})).await.unwrap()).unwrap();
    assert_eq!(after["endpoint"], "https://written.example", "{after}");
    assert_eq!(after["retry"], json!({"attempts": 4, "enabled": true}));

    let raw =
        doc::parse_document(&fs::read_to_string(temp.path().join("config.yaml")).unwrap()).unwrap();
    assert_eq!(
        raw["plugins"]["entries"]["cfg"]["settings"]["endpoint"],
        "https://written.example"
    );
    assert_eq!(
        raw["plugins"]["entries"]["cfg"]["settings"]["retry"]["policy"]["attempts"],
        4
    );
    assert!(
        raw["plugins"]["entries"]["cfg"]
            .get("legacy_only")
            .is_none()
    );

    // Direct host writes use the same validated writer and update the in-memory lookup.
    host.set_plugin_config("cfg", "deep.value", json!([1, 2, 3]))
        .await
        .unwrap();
    assert_eq!(
        host.plugin_config_lookup("cfg", "deep.value").await,
        Some(json!([1, 2, 3]))
    );
    let invalid = host
        .set_plugin_config("cfg", "plugins.entries.other.settings.token", json!("x"))
        .await
        .unwrap_err();
    assert!(invalid.to_string().contains("plugin-relative"), "{invalid}");

    // Malformed config fails closed and leaves the file byte-for-byte untouched.
    let config_path = temp.path().join("config.yaml");
    let broken = "plugins:\n  entries: [unterminated\n";
    fs::write(&config_path, broken).unwrap();
    let error = host
        .set_plugin_config("cfg", "endpoint", json!("never"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("parse profile config"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&config_path).unwrap(), broken);
    host.shutdown().await;
}

#[test]
fn concurrent_host_config_writes_preserve_every_sibling_setting() {
    let config = json!({
        "plugins": {"isolation": "in_process", "enabled": [], "disabled": []}
    });
    let temp = write_profile(&config);
    let host = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(PluginHost::load_with_options(
                temp.path(),
                config.clone(),
                default_options(temp.path(), &config),
            )),
    );
    let mut handles = Vec::new();
    for worker in 0..6 {
        let host = Arc::clone(&host);
        handles.push(std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for index in 0..4 {
                runtime
                    .block_on(host.set_plugin_config(
                        "cfg",
                        &format!("worker_{worker}_{index}"),
                        json!(index),
                    ))
                    .unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let parsed =
        doc::parse_document(&fs::read_to_string(temp.path().join("config.yaml")).unwrap()).unwrap();
    let settings = &parsed["plugins"]["entries"]["cfg"]["settings"];
    for worker in 0..6 {
        for index in 0..4 {
            assert_eq!(settings[&format!("worker_{worker}_{index}")], json!(index));
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(host.shutdown());
}

#[derive(Default)]
struct RecordingBackend {
    calls: Mutex<Vec<PluginLlmCall>>,
}

#[async_trait]
impl PluginLlmBackend for RecordingBackend {
    async fn complete(&self, call: PluginLlmCall) -> Result<PluginLlmResponse, String> {
        let text = if call.method == "complete_structured" {
            "```json\n{\"language\": \"French\"}\n```".to_owned()
        } else {
            "hello from host".to_owned()
        };
        self.calls.lock().unwrap().push(call);
        Ok(PluginLlmResponse {
            text,
            provider: Some("fake-provider".to_owned()),
            model: Some("fake-model".to_owned()),
            usage: PluginLlmUsage {
                input_tokens: 3,
                output_tokens: 5,
                total_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: None,
            },
        })
    }
}

const LLM_PLUGIN: &str = r#"
import asyncio
import json

def register(ctx):
    ctx.register_auxiliary_task("llmplug_custom", display_name="Custom")
    def plain(args):
        result = ctx.llm.complete(
            [{"role": "user", "content": "hi"}], purpose="unit", task=args.get("task")
        )
        return json.dumps({
            "text": result.text,
            "provider": result.provider,
            "model": result.model,
            "agent_id": result.agent_id,
            "usage": result.usage.total_tokens,
            "audit": result.audit,
        })
    def structured(args):
        result = ctx.llm.complete_structured(
            instructions="Extract the language",
            input=[
                {"type": "image", "data": b"\x89PNG", "mime_type": "image/png"},
                {"type": "text", "text": "bonjour"},
            ],
            json_mode=True,
            schema_name="lang",
        )
        return json.dumps({
            "parsed": result.parsed,
            "content_type": result.content_type,
            "audit": result.audit,
        })
    async def async_plain(args):
        result = await ctx.llm.acomplete([{"role": "user", "content": "async"}])
        return json.dumps({"text": result.text, "provider": result.provider})
    def override(args):
        try:
            ctx.llm.complete(
                [{"role": "user", "content": "x"}],
                provider=args.get("provider"),
                model=args.get("model"),
                agent_id=args.get("agent_id"),
                profile=args.get("profile"),
            )
            return json.dumps({"ok": True})
        except Exception as exc:
            return json.dumps({"ok": False, "type": type(exc).__name__, "error": str(exc)})
    def unavailable(args):
        try:
            ctx.llm.complete([{"role": "user", "content": "x"}])
            return json.dumps({"ok": True})
        except Exception as exc:
            return json.dumps({"ok": False, "error": str(exc)})
    for name, handler in (
        ("plain", plain),
        ("structured", structured),
        ("async_plain", async_plain),
        ("override", override),
        ("unavailable", unavailable),
    ):
        ctx.register_tool(
            name=name,
            toolset="llmplug",
            schema={"name": name, "description": name, "parameters": {"type": "object", "properties": {}}},
            handler=handler,
            effect="read_only",
        )
"#;

async fn call_json(host: &PluginHost, tool: &str, args: Value) -> Value {
    serde_json::from_str(&host.call_tool("llmplug", tool, &args).await.unwrap()).unwrap()
}

#[tokio::test]
async fn ctx_llm_trust_gates_backend_results_and_task_routing() {
    let backend = Arc::new(RecordingBackend::default());
    let config = host_config(&["llmplug"], json!({}));
    let temp = write_profile(&config);
    write_plugin(
        temp.path(),
        "llmplug",
        "name: llmplug\nversion: 1.0\ndescription: llmplug\n",
        LLM_PLUGIN,
    );
    let mut options = default_options(temp.path(), &config);
    options.llm_backend = Some(backend.clone());
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["llmplug"]);

    let plain = call_json(&host, "plain", json!({})).await;
    assert_eq!(plain["text"], "hello from host", "{plain}");
    assert_eq!(plain["provider"], "fake-provider");
    assert_eq!(plain["model"], "fake-model");
    assert_eq!(plain["agent_id"], "default");
    assert_eq!(plain["usage"], 8);
    assert_eq!(plain["audit"]["plugin_id"], "llmplug");
    assert_eq!(plain["audit"]["purpose"], "unit");

    let structured = call_json(&host, "structured", json!({})).await;
    assert_eq!(structured["parsed"], json!({"language": "French"}));
    assert_eq!(structured["content_type"], "json");
    assert_eq!(structured["audit"]["schema_name"], "lang");
    {
        let calls = backend.calls.lock().unwrap();
        let last = calls.last().unwrap();
        assert_eq!(last.method, "complete_structured");
        let content = last.messages.last().unwrap()["content"].as_array().unwrap();
        assert!(
            content.iter().any(|part| part["type"] == "image_url"
                && part["image_url"]["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("data:image/png;base64,"))),
            "{content:?}"
        );
        assert!(last.extra_body.is_some());
    }

    let async_plain = call_json(&host, "async_plain", json!({})).await;
    assert_eq!(async_plain["text"], "hello from host");

    let denied = call_json(
        &host,
        "override",
        json!({"provider": "other", "model": "m", "agent_id": "ada", "profile": "work"}),
    )
    .await;
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["type"], "PluginLlmTrustError", "{denied}");
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("cannot override the provider"),
        "{denied}"
    );

    // Update config.yaml on disk: the host resolves trust per call without a restart.
    let mut next = config.clone();
    next["plugins"]["entries"] = json!({
        "llmplug": {
            "llm": {
                "allow_provider_override": true,
                "allowed_providers": ["other"],
                "allow_model_override": true,
                "allowed_models": ["allowed-model"],
                "allow_agent_id_override": true,
                "allow_profile_override": true,
                "allow_task_override": true,
            }
        }
    });
    fs::write(
        temp.path().join("config.yaml"),
        doc::render_value(&next, false),
    )
    .unwrap();
    let allowed = call_json(
        &host,
        "override",
        json!({"provider": "other", "model": "allowed-model", "agent_id": "ada", "profile": "work"}),
    )
    .await;
    assert_eq!(allowed["ok"], true, "{allowed}");
    let disallowed = call_json(
        &host,
        "override",
        json!({"provider": "other", "model": "not-allowed"}),
    )
    .await;
    assert_eq!(disallowed["ok"], false, "{disallowed}");
    assert!(
        disallowed["error"]
            .as_str()
            .unwrap()
            .contains("allowed_models"),
        "{disallowed}"
    );

    let owned_task = call_json(&host, "plain", json!({"task": "llmplug_custom"})).await;
    assert_eq!(
        owned_task["audit"]["task"], "llmplug_custom",
        "{owned_task}"
    );
    let builtin_task = call_json(&host, "plain", json!({"task": "vision"})).await;
    assert_eq!(builtin_task["audit"]["task"], "vision", "{builtin_task}");
    host.shutdown().await;

    // No backend configured fails closed with a clear error and no plugin crash.
    let unconfigured = host_config(&["llmplug"], json!({}));
    let temp = write_profile(&unconfigured);
    write_plugin(
        temp.path(),
        "llmplug",
        "name: llmplug\nversion: 1.0\ndescription: llmplug\n",
        LLM_PLUGIN,
    );
    let host = load_host(
        temp.path(),
        &unconfigured,
        default_options(temp.path(), &unconfigured),
    )
    .await;
    let unavailable = call_json(&host, "unavailable", json!({})).await;
    assert_eq!(unavailable["ok"], false, "{unavailable}");
    assert!(
        unavailable["error"]
            .as_str()
            .unwrap()
            .contains("plugin LLM backend is not configured"),
        "{unavailable}"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn object_providers_bridge_into_native_media_registry() {
    let config = host_config(&["media"], json!({}));
    let temp = write_profile(&config);
    let init = r#"
class Painter:
    def __init__(self):
        self.name = "hostpainter"
        self.display_name = "Host Painter"
        self.available = True
        self.models = [{"id": "host-model"}]
        self.capabilities = {"modalities": ["text"], "max_reference_images": 1}

    def generate(self, prompt, aspect_ratio="landscape", **kwargs):
        return {
            "success": True,
            "image": f"{prompt}:{aspect_ratio}",
            "model": kwargs.get("model", "host-model"),
            "prompt": prompt,
            "aspect_ratio": aspect_ratio,
            "provider": "hostpainter",
            "seed": kwargs.get("seed"),
        }

class Shadow:
    name = "openai"
    def generate(self, prompt, **kwargs):
        return {"success": True}

class Filmer:
    name = "hostfilmer"
    def __init__(self):
        self.display_name = "Host Filmer"

    def generate(self, prompt, **kwargs):
        return {
            "success": True,
            "video": f"video:{prompt}",
            "model": kwargs.get("model", "host-video"),
            "prompt": prompt,
            "modality": "image" if kwargs.get("image_url") else "text",
            "aspect_ratio": kwargs.get("aspect_ratio", "16:9"),
            "duration": kwargs.get("duration", 0),
            "provider": "hostfilmer",
            "resolution": kwargs.get("resolution"),
        }

class Speaker:
    name = "hostspeaker"
    def __init__(self):
        self.voice_compatible = True

    def synthesize(self, text, output_path, **kwargs):
        with open(output_path, "w", encoding="utf-8") as handle:
            handle.write(f"{text}|{kwargs.get('format')}|{kwargs.get('voice')}")
        return output_path

class Listener:
    name = "hostlistener"
    def transcribe(self, file_path, **kwargs):
        return {
            "success": True,
            "transcript": f"heard:{file_path}:{kwargs.get('language')}",
            "provider": "hostlistener",
        }

class BrokenPainter:
    def __init__(self):
        self.name = "brokenpainter"

    def generate(self, prompt, **kwargs):
        raise RuntimeError("painter exploded")

def register(ctx):
    ctx.register_image_gen_provider(Painter())
    ctx.register_image_gen_provider(Shadow())
    ctx.register_video_gen_provider(Filmer())
    ctx.register_tts_provider(Speaker())
    ctx.register_transcription_provider(Listener())
    ctx.register_image_gen_provider(BrokenPainter())
"#;
    write_plugin(
        temp.path(),
        "media",
        "name: media\nversion: 1.0\ndescription: media\n",
        init,
    );
    let host = load_host(temp.path(), &config, default_options(temp.path(), &config)).await;
    assert_eq!(
        host.loaded_plugins().await,
        ["media"],
        "diagnostics: {:?}",
        host.diagnostics()
    );
    let registry = MediaProviderRegistry::new();
    let registered: Vec<String> = host.register_media_providers(&registry).await;
    assert!(
        registered.contains(&"image_gen:hostpainter".to_owned()),
        "{registered:?} diagnostics={:?}",
        host.diagnostics()
    );
    assert!(
        registered.contains(&"video_gen:hostfilmer".to_owned()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"tts:hostspeaker".to_owned()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"transcription:hostlistener".to_owned()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"image_gen:brokenpainter".to_owned()),
        "{registered:?}"
    );
    assert!(
        !registered.iter().any(|name| name.contains("openai")),
        "{registered:?}"
    );
    assert!(registry.image("openai").is_none());

    let image = registry.image("hostpainter").unwrap();
    assert_eq!(image.display_name(), "Host Painter");
    assert!(image.is_available());
    assert_eq!(image.list_models(), vec![json!({"id": "host-model"})]);
    let generated = image
        .generate(ImageGenRequest {
            prompt: "cat".to_owned(),
            aspect_ratio: "square".to_owned(),
            model: Some("host-model".to_owned()),
            ..ImageGenRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(generated["success"], true, "{generated}");
    assert_eq!(generated["image"], "cat:square");

    let broken = registry.image("brokenpainter").unwrap();
    let error = broken
        .generate(ImageGenRequest {
            prompt: "x".to_owned(),
            aspect_ratio: "landscape".to_owned(),
            ..ImageGenRequest::default()
        })
        .await
        .unwrap_err();
    assert!(error.error.contains("painter exploded"), "{error:?}");

    let video = registry.video("hostfilmer").unwrap();
    let generated_video = video
        .generate(VideoGenRequest {
            prompt: "sunset".to_owned(),
            model: Some("host-video".to_owned()),
            duration: Some(4),
            aspect_ratio: "9:16".to_owned(),
            resolution: "720p".to_owned(),
            ..VideoGenRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(
        generated_video["video"], "video:sunset",
        "{generated_video}"
    );
    assert_eq!(generated_video["duration"], 4);
    assert_eq!(generated_video["aspect_ratio"], "9:16");

    let speaker = registry.tts("hostspeaker").unwrap();
    assert!(speaker.voice_compatible());
    let output = temp.path().join("speech.out");
    let returned = speaker
        .synthesize(TtsRequest {
            text: "hello".to_owned(),
            output_path: output.clone(),
            voice: Some("alto".to_owned()),
            format: "mp3".to_owned(),
            ..TtsRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(returned, output.to_string_lossy());
    assert_eq!(fs::read_to_string(&output).unwrap(), "hello|mp3|alto");

    let listener = registry.stt("hostlistener").unwrap();
    let transcript = listener
        .transcribe(SttRequest {
            file_path: "audio.wav".to_owned(),
            language: Some("fr".to_owned()),
            ..SttRequest::default()
        })
        .await
        .unwrap();
    assert_eq!(transcript, "heard:audio.wav:fr");
    host.shutdown().await;
}

#[tokio::test]
async fn entrypoint_plugin_loaded_directly_from_dist_info_directory() {
    let config = host_config(&["ep-direct"], json!({}));
    let temp = write_profile(&config);
    let site = temp.path().join("site-packages");
    let dist = site.join("ep_direct-1.0.dist-info");
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("METADATA"),
        "Metadata-Version: 2.1\nName: ep-direct\nVersion: 1.0\nSummary: Direct entry point\n\n",
    )
    .unwrap();
    fs::write(
        dist.join("entry_points.txt"),
        "[hermes_agent.plugins]\nep-direct = ep_direct_mod:register\n",
    )
    .unwrap();
    fs::write(
        site.join("ep_direct_mod.py"),
        r#"
def register(ctx):
    ctx.register_tool(
        name="direct_echo",
        toolset="ep",
        schema={"name": "direct_echo", "description": "Direct echo", "parameters": {"type": "object", "properties": {}}},
        handler=lambda args: "direct-ok",
        effect="read_only",
    )
"#,
    )
    .unwrap();
    let mut options = default_options(temp.path(), &config);
    options.discovery.entry_point_paths = vec![dist];
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(
        host.loaded_plugins().await,
        ["ep-direct"],
        "diagnostics: {:?}",
        host.diagnostics()
    );
    assert_eq!(
        host.call_tool("ep-direct", "direct_echo", &json!({}))
            .await
            .unwrap(),
        "direct-ok"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn ctx_mark_and_clear_profile_run_elsewhere_round_trip() {
    let config = host_config(&["marker"], json!({}));
    let temp = write_profile(&config);
    let init = r#"
import json

def register(ctx):
    def mark(args):
        return json.dumps(ctx.mark_profile_run_elsewhere("ops"))
    def clear(args):
        return json.dumps({"removed": ctx.clear_profile_run_elsewhere("ops")})
    def invalid(args):
        try:
            ctx.mark_profile_run_elsewhere("../bad")
            return json.dumps({"rejected": False})
        except ValueError as exc:
            return json.dumps({"rejected": "profile" in str(exc)})
    for name, handler in (("mark", mark), ("clear", clear), ("invalid", invalid)):
        ctx.register_tool(
            name=name,
            toolset="marker",
            schema={"name": name, "description": name, "parameters": {"type": "object", "properties": {}}},
            handler=handler,
            effect="workspace_write",
        )
"#;
    write_plugin(
        temp.path(),
        "marker",
        "name: marker\nversion: 1.0\ndescription: marker\n",
        init,
    );
    let options = default_options(temp.path(), &config);
    let host = load_host(temp.path(), &config, options).await;
    assert_eq!(host.loaded_plugins().await, ["marker"]);

    let marked: Value =
        serde_json::from_str(&host.call_tool("marker", "mark", &json!({})).await.unwrap()).unwrap();
    assert_eq!(marked["profile"], "ops");
    assert_eq!(marked["plugin"], "marker");
    let path = temp.path().join("profiles_run_elsewhere/ops.json");
    assert!(path.is_file());
    let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["plugin"], "marker");
    assert!(
        hermes_config::profiles_run_elsewhere::run_elsewhere_for_home(
            &temp.path().join("profiles/ops")
        )
        .is_some()
    );

    let invalid: Value = serde_json::from_str(
        &host
            .call_tool("marker", "invalid", &json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(invalid["rejected"], true);

    let cleared: Value =
        serde_json::from_str(&host.call_tool("marker", "clear", &json!({})).await.unwrap())
            .unwrap();
    assert_eq!(cleared["removed"], true);
    assert!(!path.exists());
    let again: Value =
        serde_json::from_str(&host.call_tool("marker", "clear", &json!({})).await.unwrap())
            .unwrap();
    assert_eq!(again["removed"], false);
    host.shutdown().await;
}
