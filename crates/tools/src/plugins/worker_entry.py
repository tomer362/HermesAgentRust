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
import importlib.util
import inspect
import json
import logging
import os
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
        del check_fn, requires_env, is_async, emoji, default_platforms, kwargs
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
        method = message.get("method")
        if not isinstance(method, str):
            return
        if message.get("id") is None:
            if method == "cancel":
                params = message.get("params") or {}
                self.note_cancel(params.get("id"))
            return
        if method in {"hello", "load", "unload", "shutdown"}:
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

    def op_load(self, params: Dict[str, Any]) -> Dict[str, Any]:
        plugin_key = str(params.get("plugin_key") or "")
        if not plugin_key:
            raise PluginHostError("load requires plugin_key")
        path = Path(str(params.get("path") or ""))
        manifest = params.get("manifest") or {}
        if not isinstance(manifest, dict):
            manifest = {}
        # Reloading a key replaces the previous load cleanly.
        if plugin_key in self.plugins:
            self.op_unload({"plugin_key": plugin_key})
        module_name = f"_hermes_plugin_{abs(hash((plugin_key, str(path)))) % (10**12):012d}"
        state = PluginState(plugin_key, path, module_name)
        module = self._import_plugin(path, module_name)
        register = getattr(module, "register", None)
        if not callable(register):
            self._evict_module(module_name)
            raise AttributeError(f"Plugin '{manifest.get('name', plugin_key)}' has no register() function")
        ctx = RemotePluginContext(self, state, manifest)
        try:
            _await_if_needed(register(ctx))
        except BaseException:
            self._evict_module(module_name)
            raise
        state.module = module
        with self.state_lock:
            self.plugins[plugin_key] = state
        return {
            "module": getattr(module, "__name__", module_name),
            "tools": [state.tools[name]["meta"] for name in state.tool_order if name in state.tools],
            "hooks": sorted(state.hooks),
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
