"""Bounded external Python plugin worker for the Rust plugin host.

Runs as ``python -I -u -c <this file>`` (or under the configured launcher prefix). The
protocol is newline-delimited JSON over the original stdin/stdout file descriptors; stdout is
redirected to stderr before any plugin code runs so a stray ``print()`` cannot corrupt a frame.

Supported PluginContext surface: ``register_tool`` (with optional port metadata ``effect``,
``requires_approval``, ``read_only``), ``register_hook``, ``on_unload``, ``has_plugin`` and
``plugin_id`` / ``manifest``. Everything else fails the plugin load with a clear error rather
than silently pretending to work.
"""

from __future__ import annotations

import asyncio
import importlib
import importlib.util
import inspect
import itertools
import json
import logging
import os
import re
import sys
import threading
import types
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional

PROTOCOL_VERSION = 1
MAX_FRAME_BYTES = 1024 * 1024
MAX_ACTIVE = 16
MAX_ERROR_CHARS = 512
VALID_EFFECTS = {"read_only", "readonly", "read-only", "workspace_write", "external", "write", "workspace-write"}
VALID_MIDDLEWARE = {"tool_request", "tool_execution", "llm_request", "llm_execution"}
COMMAND_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
SKILL_NAME_RE = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
PROVIDER_NAME_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
SECTION_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,127}$")


class PluginHostUnsupported(RuntimeError):
    pass


class PluginHostError(RuntimeError):
    pass


def _bound(text: Any, limit: int = MAX_ERROR_CHARS) -> str:
    value = str(text)
    return value if len(value) <= limit else value[:limit] + "… [truncated]"


def _json_safe(value: Any, depth: int = 0) -> Any:
    if depth > 32:
        return _bound(value, 128)
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, bytes):
        try:
            return value.decode("utf-8")
        except Exception:
            return f"<{len(value)} bytes>"
    if isinstance(value, dict):
        return {str(key): _json_safe(item, depth + 1) for key, item in value.items()}
    if isinstance(value, (list, tuple, set, frozenset)):
        return [_json_safe(item, depth + 1) for item in value]
    try:
        return _bound(value)
    except Exception:
        return "<unserializable>"


def _normalize_handler_result(value: Any) -> Any:
    if value is None:
        return ""
    if isinstance(value, str):
        return value
    if isinstance(value, (dict, list, bool, int, float)):
        return value
    return str(value)


def _error_payload(exc: BaseException) -> Dict[str, Any]:
    return {"type": type(exc).__name__, "message": _bound(str(exc))}


def _await_if_needed(value: Any) -> Any:
    if inspect.isawaitable(value):
        return asyncio.run(value)
    return value


def _callback_kwargs(callback: Callable[..., Any], payload: Dict[str, Any]) -> Dict[str, Any]:
    try:
        parameters = inspect.signature(callback).parameters
    except (TypeError, ValueError):
        return dict(payload)
    if any(parameter.kind == inspect.Parameter.VAR_KEYWORD for parameter in parameters.values()):
        return dict(payload)
    accepted = {
        name
        for name, parameter in parameters.items()
        if parameter.kind in (inspect.Parameter.POSITIONAL_OR_KEYWORD, inspect.Parameter.KEYWORD_ONLY)
    }
    return {name: value for name, value in payload.items() if name in accepted}


class Registration:
    def __init__(self, kind: str, key: str, dispose: Optional[Callable[[], None]] = None):
        self.kind = kind
        self.key = key
        self._dispose = dispose
        self._disposed = False

    @property
    def active(self) -> bool:
        return not self._disposed

    def dispose(self) -> None:
        if self._disposed:
            return
        self._disposed = True
        if self._dispose is not None:
            self._dispose()


class PluginState:
    def __init__(self, plugin_key: str, path: Path, module_name: str):
        self.plugin_key = plugin_key
        self.path = path
        self.module_name = module_name
        self.module: Any = None
        self.tools: Dict[str, Dict[str, Any]] = {}
        self.tool_order: List[str] = []
        self.hooks: Dict[str, List[Callable[..., Any]]] = {}
        self.middleware: Dict[str, List[Callable[..., Any]]] = {}
        self.commands: Dict[str, Dict[str, Any]] = {}
        self.command_order: List[str] = []
        self.skills: Dict[str, Dict[str, Any]] = {}
        self.skill_order: List[str] = []
        self.providers: Dict[str, Dict[str, Any]] = {}
        self.provider_order: List[str] = []
        self.auxiliary_tasks: Dict[str, Dict[str, Any]] = {}
        self.auxiliary_task_order: List[str] = []
        self.sections: Dict[str, Dict[str, Any]] = {}
        self.section_order: List[str] = []
        self.unload: List[Callable[[], Any]] = []


class RemotePluginContext:
    def __init__(self, runtime: "HostRuntime", state: PluginState, manifest: Dict[str, Any]):
        self._runtime = runtime
        self._state = state
        self.manifest = types.SimpleNamespace(**manifest)
        self.plugin_id = state.plugin_key

    def _refuse(self, what: str) -> ValueError:
        return ValueError(f"Plugin '{self.manifest.name}' tried to register {what}.")

    def register_tool(
        self,
        name: str,
        toolset: str = "plugin",
        schema: Optional[Dict[str, Any]] = None,
        handler: Optional[Callable[..., Any]] = None,
        check_fn: Optional[Callable[..., Any]] = None,
        requires_env: Optional[List[str]] = None,
        is_async: bool = False,
        description: str = "",
        emoji: str = "",
        override: bool = False,
        default_platforms: Any = (),
        *,
        effect: Optional[str] = None,
        requires_approval: bool = False,
        read_only: Optional[bool] = None,
        **kwargs: Any,
    ) -> Registration:
        del check_fn, requires_env, is_async, emoji, kwargs
        if default_platforms is None:
            raw_platforms = []
        elif isinstance(default_platforms, str):
            raw_platforms = [default_platforms]
        elif isinstance(default_platforms, (list, tuple, set, frozenset)):
            raw_platforms = list(default_platforms)
        else:
            raw_platforms = []
        platforms = []
        for value in raw_platforms:
            if isinstance(value, str):
                clean = value.strip()
                if clean and len(clean) <= 64 and clean not in platforms:
                    platforms.append(clean)
        if not isinstance(name, str) or not name.strip():
            raise self._refuse("a tool with an empty name")
        name = name.strip()
        if not callable(handler):
            raise self._refuse(f"tool {name!r} without a callable handler")
        if schema is None:
            schema = {"name": name, "description": description, "parameters": {"type": "object", "properties": {}}}
        if not isinstance(schema, dict):
            raise self._refuse(f"tool {name!r} with a non-object schema")
        parameters = schema.get("parameters")
        if not isinstance(parameters, dict):
            raise self._refuse(f"tool {name!r} whose schema['parameters'] is not an object")
        clean_description = str(description or schema.get("description") or "")
        clean_toolset = str(toolset or "plugin").strip() or "plugin"
        effect_value = None if effect is None else str(effect).strip().lower()
        if effect_value is not None and effect_value not in VALID_EFFECTS:
            raise self._refuse(f"tool {name!r} with unknown effect {effect!r}")
        if read_only is True:
            effect_value = "read_only"
        metadata = {
            "name": name,
            "toolset": clean_toolset,
            "description": clean_description,
            "parameters": _json_safe(parameters),
            "effect": effect_value or "external",
            "requires_approval": bool(requires_approval),
            "read_only": bool(effect_value in {"read_only", "readonly", "read-only"}),
            "override": bool(override),
            "default_platforms": platforms,
        }
        previous = self._state.tools.get(name)
        self._state.tools[name] = {"meta": metadata, "handler": handler}
        if previous is None:
            self._state.tool_order.append(name)

        def dispose() -> None:
            current = self._state.tools.get(name)
            if current is not None and current["handler"] is handler:
                self._state.tools.pop(name, None)
                if name in self._state.tool_order:
                    self._state.tool_order.remove(name)

        return Registration("tool", name, dispose)

    def register_hook(self, hook_name: str, callback: Callable[..., Any], *, hold_stream: bool = False) -> Registration:
        del hold_stream
        if not isinstance(hook_name, str) or not hook_name.strip():
            raise self._refuse("a hook with an empty name")
        if not callable(callback):
            raise self._refuse(f"hook {hook_name!r} with a non-callable callback")
        clean = hook_name.strip()
        self._state.hooks.setdefault(clean, []).append(callback)

        def dispose() -> None:
            callbacks = self._state.hooks.get(clean)
            if callbacks and callback in callbacks:
                callbacks.remove(callback)
                if not callbacks:
                    self._state.hooks.pop(clean, None)

        return Registration("hook", clean, dispose)

    def on_unload(self, callback: Callable[[], Any]) -> Registration:
        if not callable(callback):
            raise TypeError("on_unload callback must be callable")
        self._state.unload.append(callback)

        def dispose() -> None:
            if callback in self._state.unload:
                self._state.unload.remove(callback)

        return Registration("on_unload", getattr(callback, "__name__", "callback"), dispose)

    def _host_call(self, method: str, params: Dict[str, Any]) -> Any:
        return self._runtime.host_call(method, params)

    def register_middleware(self, kind: str, callback: Callable[..., Any]) -> Registration:
        if not isinstance(kind, str) or kind.strip() not in VALID_MIDDLEWARE:
            raise self._refuse(f"middleware of unknown kind {kind!r}")
        if not callable(callback):
            raise self._refuse(f"middleware {kind!r} with a non-callable callback")
        clean = kind.strip()
        self._state.middleware.setdefault(clean, []).append(callback)

        def dispose() -> None:
            callbacks = self._state.middleware.get(clean)
            if callbacks and callback in callbacks:
                callbacks.remove(callback)
                if not callbacks:
                    self._state.middleware.pop(clean, None)

        return Registration("middleware", clean, dispose)

    def register_command(
        self,
        name: str,
        handler: Callable[..., Any],
        description: str = "",
        args_hint: str = "",
        argument_mode: Optional[str] = None,
        busy_policy: Optional[str] = None,
    ) -> Registration:
        if not isinstance(name, str):
            raise self._refuse("a command with a non-string name")
        clean = name.strip().lower().lstrip("/").replace(" ", "-")
        if not COMMAND_NAME_RE.match(clean):
            raise self._refuse(f"command with invalid name {name!r}")
        if not callable(handler):
            raise self._refuse(f"command {clean!r} without a callable handler")
        hint = str(args_hint or "").strip()
        mode = argument_mode if argument_mode in {"options", "text", "mixed"} else ("text" if hint else None)
        meta = {
            "name": clean,
            "description": str(description or "Plugin command"),
            "args_hint": hint,
            "argument_mode": mode,
            "busy_policy": "dispatch" if busy_policy == "dispatch" else None,
        }
        self._state.commands[clean] = {"meta": meta, "handler": handler}
        if clean not in self._state.command_order:
            self._state.command_order.append(clean)

        def dispose() -> None:
            current = self._state.commands.get(clean)
            if current is not None and current["handler"] is handler:
                self._state.commands.pop(clean, None)
                if clean in self._state.command_order:
                    self._state.command_order.remove(clean)

        return Registration("command", clean, dispose)

    def register_skill(
        self,
        name: str,
        path: Any,
        description: str = "",
        frontmatter: Optional[Dict[str, Any]] = None,
    ) -> Registration:
        if not isinstance(name, str) or ":" in name or not SKILL_NAME_RE.match(name):
            raise self._refuse(f"skill with invalid name {name!r}")
        if frontmatter is not None and not isinstance(frontmatter, dict):
            raise self._refuse(f"skill {name!r} with non-mapping frontmatter")
        candidate = Path(str(path))
        if not candidate.is_absolute():
            candidate = self._state.path / candidate
        if not candidate.is_file():
            raise FileNotFoundError(f"SKILL.md not found at {candidate}")
        meta = {
            "name": name,
            "namespace": str(getattr(self.manifest, "name", self._state.plugin_key)),
            "path": str(candidate),
            "description": str(description or ""),
            "frontmatter": _json_safe(dict(frontmatter or {})),
        }
        self._state.skills[name] = meta
        if name not in self._state.skill_order:
            self._state.skill_order.append(name)

        def dispose() -> None:
            current = self._state.skills.get(name)
            if current is not None and current["path"] == meta["path"]:
                self._state.skills.pop(name, None)
                if name in self._state.skill_order:
                    self._state.skill_order.remove(name)

        return Registration("skill", name, dispose)

    def register_provider(
        self,
        name: str,
        base_url: str,
        key_env: str = "",
        aliases: Any = (),
        api_mode: Optional[str] = None,
        display_name: str = "",
        model: Optional[str] = None,
    ) -> Registration:
        clean = name.strip().lower() if isinstance(name, str) else ""
        if not PROVIDER_NAME_RE.match(clean):
            raise self._refuse(f"provider with invalid name {name!r}")
        url = base_url.strip() if isinstance(base_url, str) else ""
        if not url.startswith(("https://", "http://")):
            raise self._refuse(f"provider {clean!r} with non-http(s) base_url")
        alias_list = []
        if isinstance(aliases, (list, tuple)):
            for alias in aliases:
                text = str(alias).strip().lower()
                if text and text not in alias_list:
                    alias_list.append(text)
        env_name = str(key_env or "").strip()
        if env_name and not re.match(r"^[A-Za-z_][A-Za-z0-9_]*$", env_name):
            raise self._refuse(f"provider {clean!r} with invalid key_env {key_env!r}")
        meta = {
            "name": clean,
            "base_url": url,
            "key_env": env_name,
            "aliases": alias_list,
            "api_mode": str(api_mode).strip() if api_mode is not None else None,
            "display_name": str(display_name or ""),
            "model": str(model).strip() if model else None,
        }
        self._state.providers[clean] = meta
        if clean not in self._state.provider_order:
            self._state.provider_order.append(clean)

        def dispose() -> None:
            current = self._state.providers.get(clean)
            if current is not None and current["base_url"] == url:
                self._state.providers.pop(clean, None)
                if clean in self._state.provider_order:
                    self._state.provider_order.remove(clean)

        return Registration("provider", clean, dispose)

    register_model_provider = register_provider

    def register_auxiliary_task(
        self,
        key: str,
        *,
        display_name: str = "",
        description: str = "",
        defaults: Optional[Dict[str, Any]] = None,
        inherit_from: Optional[str] = None,
    ) -> Registration:
        if not isinstance(key, str) or not key or not all(ch.isalnum() or ch == "_" for ch in key):
            raise self._refuse(f"auxiliary task with invalid key {key!r}")
        if defaults is not None and not isinstance(defaults, dict):
            raise self._refuse(f"auxiliary task {key!r} with non-mapping defaults")
        if inherit_from is not None and not isinstance(inherit_from, str):
            raise self._refuse(f"auxiliary task {key!r} with non-string inherit_from")
        meta = {
            "key": key,
            "display_name": str(display_name or key),
            "description": str(description or ""),
            "defaults": _json_safe(dict(defaults or {})),
            "inherit_from": inherit_from or None,
        }
        self._state.auxiliary_tasks[key] = meta
        if key not in self._state.auxiliary_task_order:
            self._state.auxiliary_task_order.append(key)

        def dispose() -> None:
            current = self._state.auxiliary_tasks.get(key)
            if current is not None and current["display_name"] == meta["display_name"]:
                self._state.auxiliary_tasks.pop(key, None)
                if key in self._state.auxiliary_task_order:
                    self._state.auxiliary_task_order.remove(key)

        return Registration("auxiliary_task", key, dispose)

    def register_system_prompt_section(
        self,
        id: str,
        content: Any,
        *,
        position: str = "after_memory",
        max_chars: int = 4000,
    ) -> Registration:
        if not isinstance(id, str) or not SECTION_ID_RE.match(id):
            raise self._refuse(f"system prompt section with invalid id {id!r}")
        if position != "after_memory":
            raise ValueError("system prompt section position must be one of: after_memory")
        if isinstance(max_chars, bool) or not isinstance(max_chars, int) or not 0 < max_chars <= 4000:
            raise ValueError("system prompt section max_chars must be between 1 and 4000")
        if callable(content):
            content = _await_if_needed(content({}))
        if not isinstance(content, str):
            raise TypeError("system prompt section content must be a string (or callable returning one)")
        if id in self._state.sections:
            raise ValueError(f"system prompt section {id!r} is already registered")
        meta = {
            "id": id,
            "content": content,
            "position": position,
            "max_chars": int(max_chars),
        }
        self._state.sections[id] = meta
        self._state.section_order.append(id)

        def dispose() -> None:
            current = self._state.sections.get(id)
            if current is not None and current["content"] == meta["content"]:
                self._state.sections.pop(id, None)
                if id in self._state.section_order:
                    self._state.section_order.remove(id)

        return Registration("system_prompt_section", id, dispose)

    def dispatch_tool(self, tool_name: str, args: Optional[Dict[str, Any]] = None, **kwargs: Any) -> str:
        del kwargs
        if not isinstance(tool_name, str) or not tool_name.strip():
            raise self._refuse("a tool dispatch with an empty name")
        arguments = args if isinstance(args, dict) else {}
        result = self._host_call(
            "dispatch_tool",
            {
                "plugin": self._state.plugin_key,
                "tool": tool_name.strip(),
                "args": _json_safe(arguments),
            },
        )
        if result is None:
            return ""
        if isinstance(result, str):
            return result
        return json.dumps(result, ensure_ascii=False, separators=(",", ":"))

    def get_config(self, key: str, default: Any = None) -> Any:
        if not isinstance(key, str) or not key.strip():
            raise self._refuse("a config lookup with an empty key")
        return self._host_call(
            "get_config",
            {"plugin": self._state.plugin_key, "key": key.strip(), "default": _json_safe(default)},
        )

    def register_redaction_patterns(self, patterns: Any) -> int:
        """Additively register credential-token regexes with the host redactor."""
        if not isinstance(patterns, (list, tuple)):
            return 0
        clean = [str(pattern) for pattern in patterns if isinstance(pattern, str) and pattern.strip()]
        if not clean:
            return 0
        try:
            result = self._host_call(
                "register_redaction_patterns",
                {"plugin": self._state.plugin_key, "patterns": clean},
            )
            return int(result) if isinstance(result, int) and not isinstance(result, bool) else 0
        except Exception:
            return 0

    def redact_text(self, text: Any, *, force: bool = False) -> str:
        """Scrub text through the host redactor (plugin pattern-registered secrets included)."""
        value = "" if text is None else str(text)
        if not value:
            return value
        try:
            result = self._host_call(
                "redact_text",
                {"plugin": self._state.plugin_key, "text": value, "force": bool(force)},
            )
            return result if isinstance(result, str) else value
        except Exception:
            return value

    def has_plugin(self, plugin_id: str) -> bool:
        return self._runtime.has_plugin(plugin_id)

    def __getattr__(self, name: str) -> Any:
        if name.startswith("_"):
            raise AttributeError(name)
        raise AttributeError(
            f"'RemotePluginContext' object has no attribute {name!r}; this ctx surface is not supported by "
            "the bounded external plugin worker"
        )


class HostRuntime:
    def __init__(self, reader, writer):
        self.reader = reader
        self.writer = writer
        self.write_lock = threading.Lock()
        self.state_lock = threading.RLock()
        self.plugins: Dict[str, PluginState] = {}
        self.active = 0
        self.active_lock = threading.Lock()
        self.cancelled: set = set()
        self.cancelled_lock = threading.Lock()
        self.host_pending: Dict[int, Any] = {}
        self.host_lock = threading.Lock()
        self.host_ids = itertools.count(1)
        self.stopped = threading.Event()
        self.pid = os.getpid()

    def send(self, message: Dict[str, Any]) -> None:
        try:
            data = (json.dumps(message, separators=(",", ":"), allow_nan=False) + "\n").encode("utf-8")
        except (TypeError, ValueError) as exc:
            data = (
                json.dumps(
                    {
                        "id": message.get("id"),
                        "error": {"type": "TypeError", "message": _bound(exc)},
                    },
                    separators=(",", ":"),
                )
                + "\n"
            ).encode("utf-8")
        if len(data) > MAX_FRAME_BYTES:
            data = (
                json.dumps(
                    {
                        "id": message.get("id"),
                        "error": {"type": "PayloadTooLarge", "message": "worker response exceeds frame limit"},
                    },
                    separators=(",", ":"),
                )
                + "\n"
            ).encode("utf-8")
        with self.write_lock:
            try:
                self.writer.write(data)
                self.writer.flush()
            except OSError:
                self.stopped.set()

    def has_plugin(self, plugin_id: str) -> bool:
        with self.state_lock:
            return any(key == plugin_id or state.plugin_key == plugin_id for key, state in self.plugins.items())

    def host_call(self, method: str, params: Dict[str, Any], timeout: float = 30.0) -> Any:
        """Send a nested worker->host request and wait for the host's response."""
        host_id = next(self.host_ids)
        done = threading.Event()
        box: Dict[str, Any] = {}
        with self.host_lock:
            self.host_pending[host_id] = (done, box)
        try:
            self.send({"host_id": host_id, "method": method, "params": params})
            if not done.wait(timeout):
                raise PluginHostError(f"host request {method!r} timed out")
        finally:
            with self.host_lock:
                self.host_pending.pop(host_id, None)
        if "error" in box and box["error"] is not None:
            error = box["error"]
            if isinstance(error, dict):
                raise PluginHostError(str(error.get("message") or "host request failed"))
            raise PluginHostError(str(error))
        return box.get("result")

    def resolve_host_response(self, message: Dict[str, Any]) -> None:
        host_id = message.get("host_response")
        try:
            host_id = int(host_id)
        except (TypeError, ValueError):
            return
        with self.host_lock:
            entry = self.host_pending.get(host_id)
        if entry is None:
            return
        done, box = entry
        if "error" in message and message["error"] is not None:
            box["error"] = message["error"]
        else:
            box["result"] = message.get("result")
        done.set()

    def note_cancel(self, request_id: Any) -> None:
        with self.cancelled_lock:
            self.cancelled.add(request_id)

    def was_cancelled(self, request_id: Any) -> bool:
        with self.cancelled_lock:
            if request_id in self.cancelled:
                self.cancelled.discard(request_id)
                return True
            return False

    def _reply(self, request_id: Any, result: Any = None, error: Optional[BaseException] = None) -> None:
        if error is not None:
            self.send({"id": request_id, "error": _error_payload(error)})
        else:
            self.send({"id": request_id, "result": _json_safe(result)})

    def _serve_thread(self, message: Dict[str, Any]) -> None:
        request_id = message.get("id")
        method = str(message.get("method") or "")
        params = message.get("params") or {}
        try:
            if method == "invoke":
                result = self.op_invoke(params, request_id)
            elif method == "hook":
                result = self.op_hook(params, request_id)
            elif method == "command":
                result = self.op_command(params, request_id)
            elif method == "middleware":
                result = self.op_middleware(params, request_id)
            elif method == "load":
                result = self.op_load(params)
            elif method == "unload":
                result = self.op_unload(params)
            elif method == "shutdown":
                result = self.op_shutdown(params)
            elif method == "hello":
                result = self.op_hello(params)
            elif method == "ping":
                result = {"pong": True, "pid": self.pid}
            else:
                raise PluginHostError(f"unknown worker method {method!r}")
            self._reply(request_id, result=result)
        except BaseException as exc:  # noqa: BLE001 - plugin code is untrusted
            self._reply(request_id, error=exc)
        finally:
            with self.active_lock:
                self.active = max(0, self.active - 1)

    def handle_line(self, line: bytes) -> None:
        if not line.strip():
            return
        try:
            message = json.loads(line.decode("utf-8"))
        except Exception as exc:
            sys.stderr.write(f"plugin worker: dropped malformed frame: {_bound(exc)}\n")
            return
        if not isinstance(message, dict):
            return
        if "host_response" in message:
            self.resolve_host_response(message)
            return
        method = message.get("method")
        if not isinstance(method, str):
            return
        if message.get("id") is None:
            if method == "cancel":
                params = message.get("params") or {}
                self.note_cancel(params.get("id"))
            return
        if method in {"hello", "unload", "shutdown"}:
            try:
                self._serve_thread(message)
            except Exception as exc:
                self.send({"id": message.get("id"), "error": _error_payload(exc)})
            return
        with self.active_lock:
            if self.active >= MAX_ACTIVE:
                self._reply(message.get("id"), error=PluginHostError("plugin worker is busy"))
                return
            self.active += 1
        thread = threading.Thread(
            target=self._serve_thread, args=(message,), daemon=True, name=f"plugin-worker-{message.get('id')}"
        )
        thread.start()

    def op_hello(self, _params: Dict[str, Any]) -> Dict[str, Any]:
        return {"protocol": PROTOCOL_VERSION, "pid": self.pid, "python": sys.version.split()[0]}

    def _evict_module(self, module_name: str) -> None:
        if not module_name:
            return
        for name in [name for name in sys.modules if name == module_name or name.startswith(module_name + ".")]:
            sys.modules.pop(name, None)

    def _import_plugin(self, plugin_dir: Path, module_name: str) -> Any:
        init_file = plugin_dir / "__init__.py"
        if not init_file.is_file():
            raise FileNotFoundError(f"No __init__.py in {plugin_dir}")
        spec = importlib.util.spec_from_file_location(
            module_name, init_file, submodule_search_locations=[str(plugin_dir)]
        )
        if spec is None or spec.loader is None:
            raise ImportError(f"Cannot create module spec for {init_file}")
        module = importlib.util.module_from_spec(spec)
        module.__package__ = module_name
        module.__path__ = [str(plugin_dir)]  # type: ignore[attr-defined]
        sys.modules[module_name] = module
        inserted = False
        if str(plugin_dir) not in sys.path:
            sys.path.append(str(plugin_dir))
            inserted = True
        try:
            spec.loader.exec_module(module)
        except BaseException:
            self._evict_module(module_name)
            raise
        finally:
            if inserted:
                try:
                    sys.path.remove(str(plugin_dir))
                except ValueError:
                    pass
        return module

    def _import_entrypoint(self, path: Path, entrypoint: str) -> Any:
        module_name, _, attr = entrypoint.partition(":")
        module_name = module_name.strip()
        attr = attr.strip()
        if not re.match(r"^[A-Za-z_][A-Za-z0-9_.]*$", module_name):
            raise ImportError(f"invalid entry point {entrypoint!r}")
        if path.is_dir() and str(path) not in sys.path:
            sys.path.insert(0, str(path))
        module = importlib.import_module(module_name)
        if attr:
            target = getattr(module, attr)
            if not callable(target):
                register = getattr(target, "register", None)
                if not callable(register):
                    raise AttributeError(f"Entry point {entrypoint!r} has no callable register()")
                return register
            return target
        return module

    def op_load(self, params: Dict[str, Any]) -> Dict[str, Any]:
        plugin_key = str(params.get("plugin_key") or "")
        if not plugin_key:
            raise PluginHostError("load requires plugin_key")
        path = Path(str(params.get("path") or ""))
        manifest = params.get("manifest") or {}
        if not isinstance(manifest, dict):
            manifest = {}
        entrypoint = params.get("entrypoint")
        # Reloading a key replaces the previous load cleanly.
        if plugin_key in self.plugins:
            self.op_unload({"plugin_key": plugin_key})
        module_name = f"_hermes_plugin_{abs(hash((plugin_key, str(path)))) % (10**12):012d}"
        state = PluginState(plugin_key, path, module_name)
        if isinstance(entrypoint, str) and entrypoint.strip():
            module = None
            register = self._import_entrypoint(path, entrypoint.strip())
            if not callable(register):
                raise AttributeError(f"Entry point {entrypoint!r} is not callable")
            module_name = entrypoint.split(":", 1)[0].strip()
        else:
            module = self._import_plugin(path, module_name)
            register = getattr(module, "register", None)
            if not callable(register):
                self._evict_module(module_name)
                raise AttributeError(f"Plugin '{manifest.get('name', plugin_key)}' has no register() function")
        ctx = RemotePluginContext(self, state, manifest)
        try:
            _await_if_needed(register(ctx))
        except BaseException:
            if module is not None:
                self._evict_module(module_name)
            raise
        state.module = module
        with self.state_lock:
            self.plugins[plugin_key] = state
        return {
            "module": getattr(module, "__name__", module_name) if module is not None else module_name,
            "tools": [state.tools[name]["meta"] for name in state.tool_order if name in state.tools],
            "hooks": sorted(state.hooks),
            "middleware": sorted(state.middleware),
            "commands": [state.commands[name]["meta"] for name in state.command_order if name in state.commands],
            "skills": [state.skills[name] for name in state.skill_order if name in state.skills],
            "providers": [state.providers[name] for name in state.provider_order if name in state.providers],
            "auxiliary_tasks": [
                state.auxiliary_tasks[name]
                for name in state.auxiliary_task_order
                if name in state.auxiliary_tasks
            ],
            "sections": [state.sections[name] for name in state.section_order if name in state.sections],
        }

    def op_invoke(self, params: Dict[str, Any], request_id: Any) -> Any:
        if self.was_cancelled(request_id):
            raise PluginHostError("cancelled")
        plugin_key = str(params.get("plugin") or "")
        tool_name = str(params.get("tool") or "")
        arguments = params.get("args")
        if not isinstance(arguments, dict):
            arguments = {}
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            entry = None if state is None else state.tools.get(tool_name)
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        if entry is None:
            raise PluginHostError(f"plugin tool {tool_name!r} is not registered")
        try:
            result = _await_if_needed(entry["handler"](arguments))
        except BaseException as exc:  # noqa: BLE001
            raise PluginHostError(f"Tool execution failed: {type(exc).__name__}: {_bound(str(exc))}") from exc
        return _normalize_handler_result(result)

    def op_hook(self, params: Dict[str, Any], request_id: Any) -> Any:
        if self.was_cancelled(request_id):
            raise PluginHostError("cancelled")
        plugin_key = str(params.get("plugin") or "")
        hook_name = str(params.get("hook") or "")
        payload = params.get("payload") or {}
        if not isinstance(payload, dict):
            payload = {}
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            callbacks = list(() if state is None else state.hooks.get(hook_name, ()))
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        results: List[Any] = []
        errors: List[Dict[str, Any]] = []
        for callback in callbacks:
            try:
                value = _await_if_needed(callback(**_callback_kwargs(callback, payload)))
                if value is not None:
                    results.append(_json_safe(value))
            except BaseException as exc:  # noqa: BLE001
                errors.append(_error_payload(exc))
        return {"results": results, "errors": errors}

    def op_command(self, params: Dict[str, Any], request_id: Any) -> Any:
        if self.was_cancelled(request_id):
            raise PluginHostError("cancelled")
        plugin_key = str(params.get("plugin") or "")
        command_name = str(params.get("command") or "")
        raw_args = params.get("raw_args")
        if raw_args is None:
            raw_args = ""
        raw_args = str(raw_args)
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            entry = None if state is None else state.commands.get(command_name)
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        if entry is None:
            raise PluginHostError(f"plugin command {command_name!r} is not registered")
        try:
            handler = entry["handler"]
            try:
                value = handler(raw_args)
            except TypeError:
                value = handler(args=raw_args)
            value = _await_if_needed(value)
        except BaseException as exc:  # noqa: BLE001
            raise PluginHostError(f"Command execution failed: {type(exc).__name__}: {_bound(str(exc))}") from exc
        if value is None:
            return None
        if isinstance(value, str):
            return value
        return _json_safe(value)

    def op_middleware(self, params: Dict[str, Any], request_id: Any) -> Any:
        if self.was_cancelled(request_id):
            raise PluginHostError("cancelled")
        plugin_key = str(params.get("plugin") or "")
        kind = str(params.get("kind") or "")
        payload = params.get("payload")
        payload_key = params.get("payload_key")
        if not isinstance(payload, dict):
            payload = {}
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            callbacks = [] if state is None else list(state.middleware.get(kind, ()))
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        current = dict(payload)
        results: List[Any] = []
        errors: List[Dict[str, Any]] = []
        for callback in callbacks:
            working = dict(current)
            if payload_key:
                working[payload_key] = _json_safe(current.get(payload_key))
                working["original_" + payload_key] = _json_safe(current.get("original_" + payload_key))
            try:
                value = _await_if_needed(callback(**_callback_kwargs(callback, working)))
                if value is not None:
                    safe = _json_safe(value)
                    results.append(safe)
                    if payload_key and isinstance(safe, dict) and isinstance(safe.get(payload_key), dict):
                        current[payload_key] = safe[payload_key]
            except BaseException as exc:  # noqa: BLE001
                errors.append(_error_payload(exc))
        return {"payload": _json_safe(current), "results": results, "errors": errors}

    def op_unload(self, params: Dict[str, Any]) -> Dict[str, Any]:
        plugin_key = str(params.get("plugin_key") or "")
        with self.state_lock:
            state = self.plugins.pop(plugin_key, None)
        errors: List[str] = []
        if state is not None:
            for callback in reversed(state.unload):
                try:
                    _await_if_needed(callback())
                except BaseException as exc:  # noqa: BLE001
                    errors.append(f"{type(exc).__name__}: {_bound(str(exc))}")
            self._evict_module(state.module_name)
        return {"errors": errors}

    def op_shutdown(self, _params: Dict[str, Any]) -> Dict[str, Any]:
        for plugin_key in list(self.plugins):
            self.op_unload({"plugin_key": plugin_key})
        self.stopped.set()
        return {"ok": True}


def _take_protocol_streams():
    reader = os.fdopen(os.dup(0), "rb")
    writer = os.fdopen(os.dup(1), "wb")
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    os.dup2(2, 1)
    sys.stdin = open(os.devnull, encoding="utf-8")
    sys.stdout = sys.stderr
    return reader, writer


def main() -> int:
    reader, writer = _take_protocol_streams()
    runtime = HostRuntime(reader, writer)
    while not runtime.stopped.is_set():
        line = reader.readline(MAX_FRAME_BYTES + 1)
        if not line:
            break
        if len(line) > MAX_FRAME_BYTES:
            writer.write(
                b'{"id":null,"error":{"type":"PayloadTooLarge","message":"frame exceeds limit"}}\n'
            )
            writer.flush()
            break
        runtime.handle_line(line)
    try:
        writer.flush()
    except OSError:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
