//! Subprocess-isolated plugin capability probe shared by `plugins validate` and `plugins doctor`.
//!
//! Mirrors upstream `hermes_cli/plugin_validate.py::_run_capability_probe` and the runtime probe
//! half of `hermes_cli/plugin_dev.py`: the plugin is imported in a scratch child process with a
//! throwaway `HERMES_HOME`, outbound socket connects replaced by an error, and `register(ctx)`
//! called against a recording stub context. The child prints one sentinel-prefixed JSON line with
//! the actually registered tools/hooks/middleware/commands/providers/trusted-inbound platforms.
//! `kind: model-provider` plugins register a provider profile at import through
//! `providers.register_provider`, so the probe records that instead of demanding `register(ctx)`.
//!
//! `HERMES_PLUGIN_PYTHON` overrides the interpreter executable (tests inject a fake process);
//! `HERMES_PLUGIN_PROBE_TIMEOUT_SECONDS` overrides the bounded 30 second wait.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const PROBE_SENTINEL: &str = "HERMES_VALIDATE_JSON:";
const DEFAULT_PROBE_TIMEOUT_SECONDS: u64 = 30;
const MAX_PROBE_OUTPUT_BYTES: usize = 1024 * 1024;
const STAGING_SKIPPED_DIRS: [&str; 3] = [".git", "__pycache__", ".pytest_cache"];

/// Public method names of the real `PluginContext` plus the exclusive computer-use and cron
/// provider collectors, so the stub accepts only the surfaces plugins run against.
const CONTEXT_METHODS: &[&str] = &[
    "ask_choice",
    "call_mcp",
    "cron_delivery_platforms",
    "current_cron_execution",
    "dispatch_tool",
    "emit",
    "fork_session",
    "get_config",
    "has_capability",
    "has_plugin",
    "inject_message",
    "on_unload",
    "post_card",
    "post_message",
    "redact_text",
    "register_approval_transport",
    "register_auxiliary_task",
    "register_browser_page_backend",
    "register_browser_provider",
    "register_cli_command",
    "register_command",
    "register_computer_use_provider",
    "register_context_engine",
    "register_context_reference",
    "register_cron_scheduler",
    "register_dashboard_auth_provider",
    "register_delegation_provider",
    "register_hook",
    "register_idle_task",
    "register_image_gen_provider",
    "register_locale",
    "register_locale_dir",
    "register_login_backend",
    "register_memory_provider",
    "register_middleware",
    "register_platform",
    "register_platform_handler",
    "register_redaction_patterns",
    "register_secret_source",
    "register_session_env",
    "register_skill",
    "register_slack_action_handler",
    "register_system_prompt_section",
    "register_telegram_handler",
    "register_terminal_environment_provider",
    "register_tool",
    "register_transcription_provider",
    "register_tts_provider",
    "register_video_gen_provider",
    "register_web_search_provider",
    "set_config",
    "side_question",
    "spawn_task",
    "subscribe",
];

const CONTEXT_PROPERTIES: &[&str] = &[
    "delegation_backends",
    "llm",
    "platform_actions",
    "subagent_lifecycle",
];

const PROBE_SCRIPT: &str = r##"
import importlib.util
import inspect
import json
import os
import socket
import sys
import types
from pathlib import Path

sentinel = sys.argv[1]
plugin_dir = sys.argv[2]
options = json.loads(sys.argv[3])
context_methods = set(options.get("context_methods", ()))
context_properties = set(options.get("context_properties", ()))
provider_kind = options.get("kind") == "model-provider"


def _deny_network(*_args, **_kwargs):
    raise RuntimeError("network access is disabled while Plugin Doctor runs")


socket.create_connection = _deny_network
socket.socket.connect = _deny_network
socket.socket.connect_ex = _deny_network

recorded = {
    "tools": [],
    "memory_tools": [],
    "hooks": [],
    "hook_callbacks": [],
    "middleware": [],
    "commands": [],
    "providers": [],
    "trusted_inbound": [],
}


def emit(payload):
    print(sentinel + json.dumps(payload), flush=True)


class _ProbeState:
    def __init__(self):
        home = Path(os.environ.get("HERMES_HOME") or ".")
        self.data_dir = home / "plugin-data" / "probe"
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.path = self.data_dir / "state.json"
        self.quota_bytes = 1024 * 1024
        self._data = {}

    def get(self, key, default=None):
        return self._data.get(key, default)

    def set(self, key, value):
        self._data[key] = value


class _InertService:
    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)

        def _noop(*_args, **_kwargs):
            return None

        return _noop


def _callback_info(callback):
    try:
        parameters = inspect.signature(callback).parameters.values()
        accepts_kwargs = any(
            parameter.kind == inspect.Parameter.VAR_KEYWORD for parameter in parameters
        )
    except (TypeError, ValueError):
        accepts_kwargs = False
    return {
        "name": getattr(callback, "__name__", repr(callback)),
        "accepts_kwargs": accepts_kwargs,
    }


class RecordingContext:
    plugin_config = {}
    profile_name = "default"
    plugin_id = "hermes_validate_probe_plugin"
    manifest = options.get("manifest") or {}

    def register_tool(self, name=None, *args, **kwargs):
        if name is None:
            name = kwargs.get("name", "")
        recorded["tools"].append(str(name))

    def register_hook(self, hook_name, callback, *_args, **_kwargs):
        recorded["hooks"].append(str(hook_name))
        info = _callback_info(callback)
        info["hook"] = str(hook_name)
        recorded["hook_callbacks"].append(info)

    def register_middleware(self, kind, _callback, *_args, **_kwargs):
        recorded["middleware"].append(str(kind))

    def register_command(self, name, *_args, **_kwargs):
        recorded["commands"].append(str(name))

    def register_cli_command(self, name, *_args, **_kwargs):
        recorded["commands"].append(str(name))

    def register_memory_provider(self, provider):
        try:
            schemas = provider.get_tool_schemas()
        except Exception:
            return
        for raw in schemas or []:
            name = ""
            if isinstance(raw, dict):
                name = str(raw.get("name") or "")
            elif hasattr(raw, "get"):
                try:
                    name = str(raw.get("name") or "")
                except Exception:
                    name = ""
            elif hasattr(raw, "name"):
                name = str(getattr(raw, "name") or "")
            if name:
                recorded["memory_tools"].append(name)

    def register_platform(self, name, *_args, **kwargs):
        if kwargs.get("trusted_inbound"):
            recorded["trusted_inbound"].append(str(name))

    def get_config(self, _key, default=None):
        return default

    def __getattr__(self, name):
        if name in context_methods:
            def _noop(*_args, **_kwargs):
                return None

            return _noop
        if name == "state":
            return _ProbeState()
        if name in context_properties:
            return _InertService()
        raise AttributeError(name)


if provider_kind:
    try:
        import providers as _providers  # type: ignore
    except Exception:
        _providers = types.ModuleType("providers")
        _providers.__path__ = []
        _base = types.ModuleType("providers.base")

        class ProviderProfile:
            name = ""

            def __init__(self, *args, **kwargs):
                if args and not kwargs.get("name"):
                    kwargs.setdefault("name", args[0] if isinstance(args[0], str) else "")
                for key, value in kwargs.items():
                    setattr(self, key, value)

        _base.ProviderProfile = ProviderProfile
        _providers.base = _base

        def _register_provider(profile):
            recorded["providers"].append(str(getattr(profile, "name", profile)))
            return None

        _providers.register_provider = _register_provider
        sys.modules["providers"] = _providers
        sys.modules["providers.base"] = _base
    else:
        _real_register = getattr(_providers, "register_provider", None)

        def _recording_register_provider(profile):
            recorded["providers"].append(str(getattr(profile, "name", profile)))
            if _real_register is not None:
                return _real_register(profile)
            return None

        _providers.register_provider = _recording_register_provider

try:
    spec = importlib.util.spec_from_file_location(
        "hermes_validate_probe_plugin",
        plugin_dir + "/__init__.py",
        submodule_search_locations=[plugin_dir],
    )
    if spec is None or spec.loader is None:
        emit({"error": "import failed: could not load __init__.py"})
        sys.exit(0)
    module = importlib.util.module_from_spec(spec)
    module.__path__ = [plugin_dir]
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
except Exception as exc:
    emit({"error": "import failed: %s" % exc})
    sys.exit(0)

if provider_kind:
    if not recorded["providers"]:
        emit({"error": "model-provider plugin registered no ProviderProfile at import"})
    else:
        emit(recorded)
    sys.exit(0)

register = getattr(module, "register", None)
if register is None:
    emit({"error": "no register() function"})
    sys.exit(0)

try:
    register(RecordingContext())
except Exception as exc:
    emit({"error": "register() raised: %s" % exc})
    sys.exit(0)

emit(recorded)
"##;

const DEPS_SENTINEL: &str = "HERMES_PLUGIN_DEPS_JSON:";
const DEPS_SCRIPT: &str = r##"
import importlib.metadata
import json
import re
import sys

requirements = json.loads(sys.argv[1])

try:
    from packaging.requirements import Requirement
except Exception:
    Requirement = None


def normalize(name):
    return re.sub(r"[-_.]+", "-", str(name or "")).lower()


def fallback_name(raw):
    head = str(raw).split(";", 1)[0].strip()
    match = re.match(r"^([A-Za-z0-9][A-Za-z0-9._-]*)", head)
    return match.group(1) if match else ""


missing = []
for raw in requirements:
    if Requirement is not None:
        try:
            req = Requirement(raw)
            if req.marker is not None and not req.marker.evaluate():
                continue
            try:
                version = importlib.metadata.version(req.name)
            except importlib.metadata.PackageNotFoundError:
                missing.append(raw)
                continue
            if req.specifier and not req.specifier.contains(version, prereleases=True):
                missing.append(raw)
            continue
        except Exception:
            pass
    name = fallback_name(raw)
    found = False
    if name:
        for dist in importlib.metadata.distributions():
            try:
                dist_name = dist.metadata.get("Name")
            except Exception:
                dist_name = None
            if dist_name and normalize(dist_name) == normalize(name):
                found = True
                break
    if not found:
        missing.append(raw)

print("HERMES_PLUGIN_DEPS_JSON:" + json.dumps({"missing": missing}), flush=True)
"##;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct HookCallbackInfo {
    pub hook: String,
    pub name: String,
    pub accepts_kwargs: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProbeRecord {
    pub tools: Vec<String>,
    pub memory_tools: Vec<String>,
    pub hooks: Vec<String>,
    pub hook_callbacks: Vec<HookCallbackInfo>,
    pub middleware: Vec<String>,
    pub commands: Vec<String>,
    pub providers: Vec<String>,
    pub trusted_inbound: Vec<String>,
}

fn string_values(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

impl ProbeRecord {
    fn from_payload(payload: &Value) -> Self {
        let hook_callbacks = payload
            .get("hook_callbacks")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let map = item.as_object()?;
                        Some(HookCallbackInfo {
                            hook: map.get("hook").and_then(Value::as_str)?.to_owned(),
                            name: map
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("callback")
                                .to_owned(),
                            accepts_kwargs: map
                                .get("accepts_kwargs")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            tools: string_values(payload.get("tools")),
            memory_tools: string_values(payload.get("memory_tools")),
            hooks: string_values(payload.get("hooks")),
            hook_callbacks,
            middleware: string_values(payload.get("middleware")),
            commands: string_values(payload.get("commands")),
            providers: string_values(payload.get("providers")),
            trusted_inbound: string_values(payload.get("trusted_inbound")),
        }
    }
}

fn python_executable_for(profile: Option<&Path>) -> String {
    if let Some(value) = std::env::var("HERMES_PLUGIN_PYTHON")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return value;
    }
    if let Some(profile) = profile {
        let venv = hermes_tools::plugins::pm::pm_venv_python(profile);
        if venv.is_file() {
            return venv.to_string_lossy().into_owned();
        }
    }
    if cfg!(windows) {
        "python".to_owned()
    } else {
        "python3".to_owned()
    }
}

fn configure_probe_command(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = command;
}

fn terminate_probe_child(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn probe_timeout() -> Duration {
    let seconds = std::env::var("HERMES_PLUGIN_PROBE_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_PROBE_TIMEOUT_SECONDS as f64);
    Duration::from_secs_f64(seconds.min(300.0))
}

fn read_bounded<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if out.len() < MAX_PROBE_OUTPUT_BYTES {
                        let room = MAX_PROBE_OUTPUT_BYTES - out.len();
                        out.extend_from_slice(&buffer[..count.min(room)]);
                    }
                }
            }
        }
        out
    })
}

fn run_python_bounded(
    python: &str,
    script: &str,
    args: &[String],
    label: &str,
) -> Result<String, String> {
    let mut command = Command::new(python);
    command
        .arg("-I")
        .arg("-c")
        .arg(script)
        .args(args)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_probe_command(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{label} could not start Python: {error}"))?;
    let stdout_reader = child
        .stdout
        .take()
        .map(read_bounded)
        .ok_or_else(|| format!("{label} stdout unavailable"))?;
    let stderr_reader = child
        .stderr
        .take()
        .map(read_bounded)
        .ok_or_else(|| format!("{label} stderr unavailable"))?;
    let timeout = probe_timeout();
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_probe_child(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                terminate_probe_child(&mut child);
                return Err(format!("{label} wait failed: {error}"));
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    if status.is_none() {
        return Err(format!(
            "{label} timed out after {}s",
            timeout.as_secs_f64()
        ));
    }
    let _ = stderr;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

/// Check declared Python requirements against the runtime interpreter's installed distribution
/// metadata (mirrors upstream `unsatisfied_python_requirements` without importing plugin code).
/// Returns the requirements that are missing or whose version does not satisfy the specifier.
pub(crate) fn unsatisfied_python_requirements(
    profile: Option<&Path>,
    requirements: &[String],
) -> Result<Vec<String>, String> {
    if requirements.is_empty() {
        return Ok(Vec::new());
    }
    let encoded = serde_json::to_string(requirements).map_err(|error| error.to_string())?;
    let python = python_executable_for(profile);
    let stdout = run_python_bounded(&python, DEPS_SCRIPT, &[encoded], "Python dependency check")
        .map_err(|error| error.to_string())?;
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix(DEPS_SENTINEL))
        .ok_or_else(|| "Python dependency check produced no result".to_owned())?;
    let payload: Value = serde_json::from_str(line)
        .map_err(|error| format!("Python dependency check returned invalid JSON: {error}"))?;
    Ok(payload
        .get("missing")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or(requirements.to_vec()))
}

/// Run the recording capability probe against `plugin_dir` in a scratch subprocess.
///
/// `home` lets `plugins doctor` pass the staged temporary home it also copied the plugin into;
/// `validate` passes `None` and the probe creates (and removes) its own throwaway home.
pub(crate) fn run_capability_probe_in_home(
    plugin_dir: &Path,
    kind: &str,
    manifest: &Value,
    home: Option<&Path>,
    profile: Option<&Path>,
) -> Result<ProbeRecord, String> {
    if !plugin_dir.join("__init__.py").is_file() {
        return Err("no __init__.py to import".to_owned());
    }
    let scratch;
    let home_path = match home {
        Some(path) => path,
        None => {
            scratch = tempfile::Builder::new()
                .prefix("hermes-validate-")
                .tempdir()
                .map_err(|error| format!("create probe scratch home: {error}"))?;
            scratch.path()
        }
    };
    let _ = fs::create_dir_all(home_path.join("bundled-plugins"));
    let _ = fs::create_dir_all(home_path.join("plugins"));
    let options = serde_json::json!({
        "kind": kind,
        "manifest": manifest,
        "context_methods": CONTEXT_METHODS,
        "context_properties": CONTEXT_PROPERTIES,
    });
    let mut command = Command::new(python_executable_for(profile));
    command
        .arg("-I")
        .arg("-c")
        .arg(PROBE_SCRIPT)
        .arg(PROBE_SENTINEL)
        .arg(plugin_dir.to_string_lossy().into_owned())
        .arg(options.to_string())
        .env("HERMES_HOME", home_path)
        .env("HERMES_BUNDLED_PLUGINS", home_path.join("bundled-plugins"))
        .env("HERMES_ENABLE_PROJECT_PLUGINS", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_probe_command(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("capability probe could not start Python: {error}"))?;
    let stdout_reader = child
        .stdout
        .take()
        .map(read_bounded)
        .ok_or_else(|| "capability probe stdout unavailable".to_owned())?;
    let stderr_reader = child
        .stderr
        .take()
        .map(read_bounded)
        .ok_or_else(|| "capability probe stderr unavailable".to_owned())?;
    let timeout = probe_timeout();
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_probe_child(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                terminate_probe_child(&mut child);
                return Err(format!("capability probe wait failed: {error}"));
            }
        }
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let Some(status) = status else {
        return Err(format!(
            "capability probe timed out after {}s",
            timeout.as_secs_f64()
        ));
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let mut payload: Option<Value> = None;
    for line in stdout.lines() {
        if let Some(raw) = line.strip_prefix(PROBE_SENTINEL) {
            payload = serde_json::from_str::<Value>(raw).ok();
        }
    }
    let Some(payload) = payload else {
        let err = String::from_utf8_lossy(&stderr).trim().to_owned();
        let err = if err.len() > 600 {
            format!("{}...", &err[..600])
        } else {
            err
        };
        return Err(format!(
            "capability probe produced no result (exit {}){}",
            status.code().unwrap_or(-1),
            if err.is_empty() {
                String::new()
            } else {
                format!(": {err}")
            }
        ));
    };
    if let Some(error) = payload.get("error").and_then(Value::as_str) {
        return Err(error.to_owned());
    }
    Ok(ProbeRecord::from_payload(&payload))
}

/// Staged copy of a plugin under a throwaway `HERMES_HOME`, with `plugins/` populated so the
/// runtime layout matches discovery (category members keep their `category/member` layout).
pub(crate) struct StagedPlugin {
    pub _temp: TempDir,
    pub home: PathBuf,
    pub path: PathBuf,
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn copy_stage_dir(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let entries = fs::read_dir(source).map_err(|error| error.to_string())?;
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if STAGING_SKIPPED_DIRS.contains(&name) || name.ends_with(".pyc") {
            continue;
        }
        if child.is_symlink() {
            continue;
        }
        let target = destination.join(name);
        if child.is_dir() {
            copy_stage_dir(&child, &target)?;
        } else if child.is_file() {
            fs::copy(&child, &target)
                .map_err(|error| format!("copy {}: {error}", child.display()))?;
        }
    }
    Ok(())
}

/// Copy `source` into a fresh temporary `HERMES_HOME/plugins` staging tree. When `category` is
/// set (a manifest-less category directory), the member is staged under that category name so the
/// discovery key layout mirrors upstream.
pub(crate) fn stage_plugin(source: &Path, category: Option<&str>) -> Result<StagedPlugin, String> {
    let temp = tempfile::Builder::new()
        .prefix("hermes-plugin-doctor-")
        .tempdir()
        .map_err(|error| format!("create doctor staging home: {error}"))?;
    let home = temp.path().to_path_buf();
    let plugins_root = home.join("plugins");
    fs::create_dir_all(&plugins_root).map_err(|error| error.to_string())?;
    fs::create_dir_all(home.join("bundled-plugins")).map_err(|error| error.to_string())?;
    let member_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("plugin");
    let staged = match category {
        Some(category) => plugins_root.join(category).join(member_name),
        None => plugins_root.join(member_name),
    };
    let real_source = canonical_or_self(source);
    let destination_parent = staged.parent().unwrap_or(&plugins_root).to_path_buf();
    let real_destination_parent = canonical_or_self(&destination_parent);
    if real_source.starts_with(&real_destination_parent)
        || real_destination_parent.starts_with(&real_source)
    {
        return Err(format!(
            "Refusing to stage {}: it leads into Doctor's temporary directory {}, so the copy would recurse into itself. Point TMPDIR outside the plugin and remove links to it.",
            source.display(),
            temp.path().display()
        ));
    }
    copy_stage_dir(source, &staged)?;
    Ok(StagedPlugin {
        _temp: temp,
        home,
        path: staged,
    })
}
