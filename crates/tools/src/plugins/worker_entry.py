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
import base64
from dataclasses import dataclass, field
import importlib
import importlib.util
import inspect
import itertools
import json
import logging
import math
import os
import re
import sys
import threading
import types
from pathlib import Path
from collections.abc import Mapping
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
OBJECT_PROVIDER_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
OBJECT_PROVIDER_KINDS = {
    "image_gen",
    "video_gen",
    "web_search",
    "browser",
    "terminal_environment",
    "secret_source",
    "tts",
    "transcription",
    "delegation",
    "context_engine",
    "context_reference",
    "memory",
}
UNSUPPORTED_CTX_METHODS = {
    "register_login_backend": "browser-vault fills hold a server-local context manager",
    "register_browser_page_backend": "browser-vault fill scripts carry credentials that stay in the Hermes process",
    "register_platform": "platform adapters run on the gateway's event loop with native SDK clients",
    "register_platform_handler": "the handler factory receives the platform's native SDK client",
    "register_telegram_handler": "the handler factory receives the native Telegram Application",
    "register_slack_action_handler": "the callback receives native slack_bolt ack/body objects",
    "register_dashboard_auth_provider": "dashboard auth is owned by the launch process, not a profile",
    "register_approval_transport": "approval transports hold the live approval request/response channel",
    "post_message": "the returned handle is bound to the gateway's event loop and live adapter",
    "apost_message": "the returned handle is bound to the gateway's event loop and live adapter",
    "fork_session": "the returned handle tracks a fork thread of the live session agent in the Hermes process",
    "post_card": "the card is admitted on the gateway's event loop into a session it owns",
    "apost_card": "the card is admitted on the gateway's event loop into a session it owns",
}
SKIPPED_CTX_METHODS = {}
BLUEPRINT_KEY_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
SESSION_ENV_NAME_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$")
LOCALE_LANG_RE = re.compile(r"^[a-z]{2,3}(?:-[a-z0-9]{2,8})*$")
LOCALE_FILE_RE = re.compile(r"^(?P<lang>[a-z]{2,3}(?:-[a-z0-9]{2,8})*)(?:\.(?P<surface>[a-z]+))?\.ya?ml$")
LOCALE_SURFACES = {"core", "tui", "desktop"}
MAX_LOCALE_KEYS = 4000
MAX_LOCALE_KEY_CHARS = 256
MAX_LOCALE_VALUE_CHARS = 8000


def _flatten_locale(source, prefix="", out=None):
    if out is None:
        out = {}
    if isinstance(source, Mapping):
        for key, value in source.items():
            path = f"{prefix}.{key}" if prefix else str(key)
            _flatten_locale(value, path, out)
    elif isinstance(source, str):
        if not prefix:
            raise ValueError("locale catalog must be a mapping of keys to text")
        if len(out) < MAX_LOCALE_KEYS and len(prefix) <= MAX_LOCALE_KEY_CHARS:
            out[prefix] = source[:MAX_LOCALE_VALUE_CHARS]
    return out

CONFIG_KEY_SEGMENT_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}")
RESERVED_CONFIG_ROOTS = frozenset({"model", "plugins", "security", "settings"})
_JSON_FENCE_RE = re.compile(r"```(?:json)?\s*(.+?)```", re.DOTALL | re.IGNORECASE)
_NOT_JSON = object()


class PluginHostUnsupported(RuntimeError):
    pass


class PluginHostError(RuntimeError):
    pass


class PluginLlmTrustError(PermissionError):
    """Raised when a plugin attempts an LLM override without host trust."""


def _plugin_config_segments(key: Any) -> tuple:
    if not isinstance(key, str):
        raise ValueError("Expected a plugin-relative config key string")
    segments = tuple(key.split("."))
    invalid = not key or "/" in key or "\\" in key or segments[0].lower() in RESERVED_CONFIG_ROOTS
    if invalid or not all(CONFIG_KEY_SEGMENT_RE.fullmatch(segment) for segment in segments):
        raise ValueError(
            "Expected a plugin-relative config key such as 'endpoint' or "
            "'retry.policy'; global, cross-plugin, and traversal paths are forbidden"
        )
    return segments


@dataclass
class PluginLlmTextInput:
    text: str
    type: str = "text"


@dataclass
class PluginLlmImageInput:
    data: Optional[bytes] = None
    url: Optional[str] = None
    mime_type: str = "image/png"
    file_name: str = ""
    type: str = "image"


@dataclass
class PluginLlmUsage:
    input_tokens: int = 0
    output_tokens: int = 0
    total_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    cost_usd: Optional[float] = None


@dataclass
class PluginLlmCompleteResult:
    text: str
    provider: str
    model: str
    agent_id: str
    usage: PluginLlmUsage = field(default_factory=PluginLlmUsage)
    audit: Dict[str, Any] = field(default_factory=dict)


@dataclass
class PluginLlmStructuredResult:
    text: str
    provider: str
    model: str
    agent_id: str
    usage: PluginLlmUsage = field(default_factory=PluginLlmUsage)
    parsed: Optional[Any] = None
    content_type: str = "text"
    audit: Dict[str, Any] = field(default_factory=dict)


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
        self.object_providers: Dict[tuple, Dict[str, Any]] = {}
        self.object_provider_order: List[tuple] = []
        self.auxiliary_tasks: Dict[str, Dict[str, Any]] = {}
        self.auxiliary_task_order: List[str] = []
        self.sections: Dict[str, Dict[str, Any]] = {}
        self.section_order: List[str] = []
        self.cli_commands: Dict[str, Dict[str, Any]] = {}
        self.cli_command_order: List[str] = []
        self.automation_blueprints: Dict[str, Dict[str, Any]] = {}
        self.blueprint_order: List[str] = []
        self.session_env: List[Dict[str, Any]] = []
        self.locales: List[Dict[str, Any]] = []
        self.unload: List[Callable[[], Any]] = []


def _json_or_missing(candidate: str) -> Any:
    try:
        return json.loads(candidate)
    except (TypeError, ValueError):
        return _NOT_JSON


def _strip_code_fences(text: str) -> str:
    match = _JSON_FENCE_RE.search(text)
    return match.group(1).strip() if match else text.strip()


def _check_schema(parsed: Any, json_schema: Optional[Any]) -> None:
    if json_schema is None:
        return
    try:
        import jsonschema  # type: ignore[import-untyped]
        jsonschema.validate(parsed, json_schema)
    except ImportError:
        return
    except Exception as exc:
        message = getattr(exc, "message", None) or str(exc)
        raise ValueError(f"Plugin LLM structured output did not match schema: {message}") from exc


def _whole_reply(whole: str, json_schema: Optional[Any]) -> Any:
    try:
        parsed = _json_or_missing(whole)
        if parsed is not _NOT_JSON:
            _check_schema(parsed, json_schema)
        return parsed
    except Exception:
        return _NOT_JSON


def _parse_structured_text(*, text: str, json_mode: bool, json_schema: Optional[Any]) -> tuple:
    if not (json_mode or json_schema is not None) or not text:
        return None, "text"
    fenced, whole = _strip_code_fences(text), text.strip()
    parsed = _json_or_missing(fenced)
    if parsed is not _NOT_JSON:
        try:
            _check_schema(parsed, json_schema)
            return parsed, "json"
        except ValueError:
            if whole == fenced or (parsed := _whole_reply(whole, json_schema)) is _NOT_JSON:
                raise
            return parsed, "json"
    if whole != fenced:
        parsed = _whole_reply(whole, json_schema)
        if parsed is not _NOT_JSON:
            return parsed, "json"
    return None, "text"


def _normalize_input_block(block: Any) -> Dict[str, Any]:
    if isinstance(block, dict):
        kind = block.get("type")
        if kind == "text":
            if not isinstance(block.get("text"), str):
                raise ValueError("text input block requires 'text' string")
            return {"type": "text", "text": block["text"]}
        if kind == "image":
            if "data" not in block and not block.get("url"):
                raise ValueError("image input block requires 'data' bytes or 'url'")
            return {
                "type": "image",
                "data": block.get("data"),
                "url": block.get("url"),
                "mime_type": block.get("mime_type") or "image/png",
                "file_name": block.get("file_name") or "",
            }
        raise ValueError(f"Unknown input block type: {kind!r}")
    if hasattr(block, "text") and not hasattr(block, "data") and not hasattr(block, "url"):
        text = getattr(block, "text")
        if not isinstance(text, str):
            raise ValueError("text input block requires 'text' string")
        return {"type": "text", "text": text}
    if hasattr(block, "data") or hasattr(block, "url"):
        data = getattr(block, "data", None)
        url = getattr(block, "url", None)
        if data is None and not url:
            raise ValueError("image input block requires 'data' bytes or 'url'")
        return {
            "type": "image",
            "data": data,
            "url": url,
            "mime_type": getattr(block, "mime_type", None) or "image/png",
            "file_name": getattr(block, "file_name", "") or "",
        }
    raise ValueError(f"Unsupported input block: {type(block).__name__}")


def _image_part(norm: Dict[str, Any]) -> Dict[str, Any]:
    url = norm.get("url")
    if not url:
        data = norm.get("data") or b""
        if not isinstance(data, (bytes, bytearray)):
            raise ValueError("image input 'data' must be bytes")
        url = f"data:{norm.get('mime_type') or 'image/png'};base64,{base64.b64encode(bytes(data)).decode('ascii')}"
    return {"type": "image_url", "image_url": {"url": url}}


def _build_structured_messages(
    *, instructions: str, inputs: List[Any], json_mode: bool, json_schema: Optional[Any],
    schema_name: Optional[str], system_prompt: Optional[str],
) -> List[Dict[str, Any]]:
    messages: List[Dict[str, Any]] = []
    sys_parts: List[str] = [system_prompt.strip()] if isinstance(system_prompt, str) and system_prompt.strip() else []
    if json_mode or json_schema is not None:
        sys_parts.append(
            "Respond with a single JSON object that matches the requested shape. "
            "Do not include prose or markdown fences."
        )
    if sys_parts:
        messages.append({"role": "system", "content": "\n\n".join(sys_parts)})
    header = instructions.strip()
    if schema_name:
        header = f"{header}\n\nSchema name: {schema_name}"
    if json_schema is not None:
        try:
            schema_text = json.dumps(json_schema, ensure_ascii=False, sort_keys=True)
        except (TypeError, ValueError):
            schema_text = str(json_schema)
        header = f"{header}\n\nJSON schema:\n{schema_text}"
    user_parts: List[Dict[str, Any]] = [{"type": "text", "text": header}]
    for block in inputs:
        norm = _normalize_input_block(block)
        user_parts.append(
            {"type": "text", "text": norm["text"]} if norm["type"] == "text" else _image_part(norm)
        )
    messages.append({"role": "user", "content": user_parts})
    return messages


def _json_response_format(*, json_mode: bool, json_schema: Optional[Any]) -> Optional[Dict[str, Any]]:
    if json_schema is not None:
        schema = {"name": "plugin_structured_output", "schema": json_schema, "strict": False}
        return {"response_format": {"type": "json_schema", "json_schema": schema}}
    if json_mode:
        return {"response_format": {"type": "json_object"}}
    return None


class RemotePluginLlm:
    """``ctx.llm``: host-owned, trust-gated LLM access for one plugin."""

    def __init__(self, ctx: "RemotePluginContext"):
        self._ctx = ctx
        self._plugin_key = ctx._state.plugin_key

    def _call(
        self,
        method: str,
        messages: List[Dict[str, Any]],
        *,
        extra_body: Optional[Dict[str, Any]] = None,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        temperature: Optional[float] = None,
        max_tokens: Optional[int] = None,
        timeout: Optional[float] = None,
        agent_id: Optional[str] = None,
        profile: Optional[str] = None,
        purpose: Optional[str] = None,
        task: Optional[str] = None,
        schema_name: Optional[str] = None,
    ) -> Dict[str, Any]:
        params: Dict[str, Any] = {
            "plugin": self._plugin_key,
            "method": method,
            "messages": _json_safe(messages),
            "provider": provider,
            "model": model,
            "temperature": temperature,
            "max_tokens": max_tokens,
            "timeout": timeout,
            "agent_id": agent_id,
            "profile": profile,
            "purpose": purpose,
            "task": task,
        }
        if extra_body is not None:
            params["extra_body"] = _json_safe(extra_body)
        if schema_name is not None:
            params["schema_name"] = schema_name
        wait = 125.0
        if isinstance(timeout, (int, float)) and not isinstance(timeout, bool) and timeout > 0:
            wait = min(610.0, float(timeout) + 5.0)
        result = self._ctx._host_call("llm_complete", params, timeout=wait)
        if not isinstance(result, dict):
            raise PluginHostError("plugin LLM host returned a non-object result")
        return result

    @staticmethod
    def _usage(data: Any) -> PluginLlmUsage:
        if not isinstance(data, dict):
            return PluginLlmUsage()
        return PluginLlmUsage(
            input_tokens=int(data.get("input_tokens") or 0),
            output_tokens=int(data.get("output_tokens") or 0),
            total_tokens=int(data.get("total_tokens") or 0),
            cache_read_tokens=int(data.get("cache_read_tokens") or 0),
            cache_write_tokens=int(data.get("cache_write_tokens") or 0),
            cost_usd=data.get("cost_usd"),
        )

    def _result(self, result: Dict[str, Any], extra: Optional[Dict[str, Any]] = None):
        text = result.get("text") if isinstance(result.get("text"), str) else ""
        provider = str(result.get("provider") or "auto")
        model = str(result.get("model") or "default")
        agent_id = str(result.get("agent_id") or "default")
        usage = self._usage(result.get("usage"))
        audit = result.get("audit") if isinstance(result.get("audit"), dict) else {}
        if extra is None:
            return text, provider, model, agent_id, usage, audit
        return text, provider, model, agent_id, usage, extra, audit

    def complete(
        self,
        messages: Any,
        *,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        temperature: Optional[float] = None,
        max_tokens: Optional[int] = None,
        timeout: Optional[float] = None,
        agent_id: Optional[str] = None,
        profile: Optional[str] = None,
        purpose: Optional[str] = None,
        task: Optional[str] = None,
    ) -> PluginLlmCompleteResult:
        if not isinstance(messages, (list, tuple)):
            raise TypeError("complete() requires a messages list")
        result = self._call(
            "complete",
            list(messages),
            provider=provider,
            model=model,
            temperature=temperature,
            max_tokens=max_tokens,
            timeout=timeout,
            agent_id=agent_id,
            profile=profile,
            purpose=purpose,
            task=task,
        )
        text, prov, mod, agent, usage, audit = self._result(result)
        return PluginLlmCompleteResult(
            text=text, provider=prov, model=mod, agent_id=agent, usage=usage, audit=audit
        )

    def complete_structured(
        self,
        *,
        instructions: str,
        input: Any,
        json_schema: Optional[Any] = None,
        json_mode: bool = False,
        schema_name: Optional[str] = None,
        system_prompt: Optional[str] = None,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        temperature: Optional[float] = None,
        max_tokens: Optional[int] = None,
        timeout: Optional[float] = None,
        agent_id: Optional[str] = None,
        profile: Optional[str] = None,
        purpose: Optional[str] = None,
        task: Optional[str] = None,
    ) -> PluginLlmStructuredResult:
        if not isinstance(instructions, str) or not instructions.strip():
            raise ValueError("complete_structured requires non-empty instructions")
        blocks = list(input) if isinstance(input, (list, tuple)) else None
        if not blocks:
            raise ValueError("complete_structured requires at least one input block")
        messages = _build_structured_messages(
            instructions=instructions,
            inputs=blocks,
            json_mode=bool(json_mode),
            json_schema=json_schema,
            schema_name=schema_name,
            system_prompt=system_prompt,
        )
        extra_body = _json_response_format(json_mode=bool(json_mode), json_schema=json_schema)
        result = self._call(
            "complete_structured",
            messages,
            extra_body=extra_body,
            provider=provider,
            model=model,
            temperature=temperature,
            max_tokens=max_tokens,
            timeout=timeout,
            agent_id=agent_id,
            profile=profile,
            purpose=purpose,
            task=task,
            schema_name=schema_name,
        )
        text, prov, mod, agent, usage, audit = self._result(result)
        parsed, content_type = _parse_structured_text(
            text=text, json_mode=bool(json_mode), json_schema=json_schema
        )
        return PluginLlmStructuredResult(
            text=text,
            provider=prov,
            model=mod,
            agent_id=agent,
            usage=usage,
            parsed=parsed,
            content_type=content_type,
            audit=audit,
        )

    async def acomplete(self, messages: Any, **kwargs: Any) -> PluginLlmCompleteResult:
        return self.complete(messages, **kwargs)

    async def acomplete_structured(self, **kwargs: Any) -> PluginLlmStructuredResult:
        return self.complete_structured(**kwargs)


class RemotePluginContext:
    def __init__(self, runtime: "HostRuntime", state: PluginState, manifest: Dict[str, Any]):
        self._runtime = runtime
        self._state = state
        self.manifest = types.SimpleNamespace(**manifest)
        self.plugin_id = state.plugin_key
        self.profile_name = manifest.get("profile_name") if isinstance(manifest, dict) else None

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
        max_result_size_chars: Any = None,
        deadline_floor: Any = None,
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
        result_cap = None
        if not isinstance(max_result_size_chars, bool) and isinstance(max_result_size_chars, (int, float)):
            try:
                cap = int(max_result_size_chars)
            except (OverflowError, ValueError):
                cap = 0
            if 0 < cap <= 2_000_000:
                result_cap = cap
        deadline_seconds = None
        if not callable(deadline_floor) and not isinstance(deadline_floor, bool) and isinstance(deadline_floor, (int, float)):
            try:
                candidate = float(deadline_floor)
            except (OverflowError, ValueError):
                candidate = 0.0
            if math.isfinite(candidate) and 0 < candidate <= 86_400:
                deadline_seconds = candidate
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
            "max_result_size_chars": result_cap,
            "deadline_floor_seconds": deadline_seconds,
        }
        previous = self._state.tools.get(name)
        self._state.tools[name] = {"meta": metadata, "handler": handler, "deadline_floor": deadline_floor}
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

    def _host_call(self, method: str, params: Dict[str, Any], timeout: float = 30.0) -> Any:
        return self._runtime.host_call(method, params, timeout=timeout)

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

    def _register_object_provider(
        self,
        kind: str,
        provider: Any,
        *,
        name_attr: str = "name",
        normalize: bool = True,
    ) -> Registration:
        if kind not in OBJECT_PROVIDER_KINDS:
            raise self._refuse(f"unknown provider kind {kind!r}")
        if provider is None or isinstance(provider, (str, bytes, int, float, bool, list, tuple, dict, set)):
            raise self._refuse(f"{kind} provider without a provider object")
        raw_name = getattr(provider, name_attr, None)
        if callable(raw_name):
            try:
                raw_name = raw_name()
            except Exception:
                raw_name = None
        if not isinstance(raw_name, str) or not raw_name.strip():
            raise self._refuse(f"{kind} provider with invalid {name_attr}")
        name = raw_name.strip()
        if normalize:
            name = name.lower()
        if not OBJECT_PROVIDER_NAME_RE.match(name) or ".." in name:
            raise self._refuse(f"{kind} provider with invalid name {raw_name!r}")
        methods: List[str] = []
        for attr in dir(provider):
            if attr.startswith("_"):
                continue
            try:
                value = getattr(provider, attr)
            except Exception:
                continue
            if callable(value):
                methods.append(attr)
        methods = sorted(set(methods))[:128]
        attributes: Dict[str, Any] = {}
        try:
            names = sorted(vars(provider)) if hasattr(provider, "__dict__") else []
        except Exception:
            names = []
        for attr in names[:32]:
            if attr.startswith("_") or attr in methods:
                continue
            try:
                value = getattr(provider, attr)
            except Exception:
                continue
            if value is None or isinstance(value, (bool, int, float, str)):
                clean = _json_safe(value)
                if isinstance(clean, str) and len(clean) > 512:
                    clean = clean[:512]
                attributes[attr] = clean
            elif isinstance(value, (dict, list, tuple)):
                clean = _json_safe(value)
                try:
                    encoded = json.dumps(clean, separators=(",", ":"), ensure_ascii=False)
                except (TypeError, ValueError):
                    continue
                if len(encoded) <= 16384:
                    attributes[attr] = clean
        descriptor = {
            "kind": kind,
            "name": name,
            "type": type(provider).__name__,
            "methods": methods,
            "attributes": attributes,
        }
        key = (kind, name)
        previous = self._state.object_providers.get(key)
        self._state.object_providers[key] = {"descriptor": descriptor, "object": provider}
        if previous is None:
            self._state.object_provider_order.append(key)

        def dispose() -> None:
            current = self._state.object_providers.get(key)
            if current is not None and current["object"] is provider:
                self._state.object_providers.pop(key, None)
                if key in self._state.object_provider_order:
                    self._state.object_provider_order.remove(key)

        return Registration(kind, name, dispose)

    def register_image_gen_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("image_gen", provider)

    def register_video_gen_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("video_gen", provider)

    def register_web_search_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("web_search", provider)

    def register_browser_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("browser", provider)

    def register_terminal_environment_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("terminal_environment", provider)

    def register_secret_source(self, source: Any) -> Registration:
        return self._register_object_provider("secret_source", source, normalize=False)

    def register_tts_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("tts", provider)

    def register_transcription_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("transcription", provider)

    def register_delegation_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("delegation", provider)

    def register_context_engine(self, engine: Any) -> Registration:
        return self._register_object_provider("context_engine", engine)

    def register_context_reference(self, provider: Any) -> Registration:
        return self._register_object_provider("context_reference", provider, name_attr="prefix")

    def register_memory_provider(self, provider: Any) -> Registration:
        return self._register_object_provider("memory", provider)

    @property
    def state(self) -> "RemotePluginState":
        return RemotePluginState(self)

    def emit(self, event: str, payload: Optional[Dict[str, Any]] = None) -> int:
        if not isinstance(event, str) or not event.strip():
            raise ValueError(f"Plugin '{self.plugin_id}' emit() requires a non-empty event name")
        clean = event.strip()
        if ":" in clean:
            raise ValueError(
                f"Plugin '{self.plugin_id}' may not emit namespaced event {event!r}: emit only the bare event name"
            )
        if payload is not None and not isinstance(payload, dict):
            raise TypeError(f"Plugin '{self.plugin_id}' emit() payload must be a dict or None")
        return self._runtime.dispatch_event(f"{self.plugin_id}:{clean}", payload or {})

    def subscribe(self, event: str, callback: Callable[..., Any]) -> None:
        if not isinstance(event, str) or not event.strip():
            raise ValueError(f"Plugin '{self.manifest.name}' subscribe() requires a non-empty event name")
        if not callable(callback):
            raise TypeError(f"Plugin '{self.manifest.name}' subscribe() callback must be callable")
        self._runtime.subscribe(self._state.plugin_key, event.strip(), callback)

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
        dynamic = callable(content)
        if not dynamic and not isinstance(content, str):
            raise TypeError("system prompt section content must be a string (or callable returning one)")
        if id in self._state.sections:
            raise ValueError(f"system prompt section {id!r} is already registered")
        meta = {
            "id": id,
            "content": "" if dynamic else content,
            "position": position,
            "max_chars": int(max_chars),
            "dynamic": dynamic,
        }
        self._state.sections[id] = {"meta": meta, "content": content}
        self._state.section_order.append(id)

        def dispose() -> None:
            current = self._state.sections.get(id)
            if current is not None and current["meta"]["content"] == meta["content"]:
                self._state.sections.pop(id, None)
                if id in self._state.section_order:
                    self._state.section_order.remove(id)

        return Registration("system_prompt_section", id, dispose)

    def register_cli_command(
        self,
        name: str,
        help: str = "",
        setup_fn: Optional[Callable[..., Any]] = None,
        handler_fn: Optional[Callable[..., Any]] = None,
        description: str = "",
    ) -> Registration:
        """Register a `hermes <name>` subcommand. The host validates/projects the metadata and
        can execute `handler_fn(raw_args)` through the worker protocol; argparse ``setup_fn``
        is accepted for source compatibility but cannot build the host's clap parser."""
        if not isinstance(name, str):
            raise self._refuse("a CLI command with a non-string name")
        clean = name.strip().lower()
        if not COMMAND_NAME_RE.match(clean):
            raise self._refuse(f"CLI command with invalid name {name!r}")
        if setup_fn is not None and not callable(setup_fn):
            raise self._refuse(f"CLI command {clean!r} with a non-callable setup_fn")
        if handler_fn is not None and not callable(handler_fn):
            raise self._refuse(f"CLI command {clean!r} with a non-callable handler_fn")
        if setup_fn is None and handler_fn is None:
            raise self._refuse(f"CLI command {clean!r} without a setup_fn or handler_fn")
        meta = {
            "name": clean,
            "help": str(help or ""),
            "description": str(description or ""),
            "has_handler": callable(handler_fn),
        }
        self._state.cli_commands[clean] = {"meta": meta, "handler": handler_fn}
        if clean not in self._state.cli_command_order:
            self._state.cli_command_order.append(clean)

        def dispose() -> None:
            current = self._state.cli_commands.get(clean)
            if current is not None and current["handler"] is handler_fn:
                self._state.cli_commands.pop(clean, None)
                if clean in self._state.cli_command_order:
                    self._state.cli_command_order.remove(clean)

        return Registration("cli_command", clean, dispose)

    def register_automation_blueprint(
        self,
        key: str,
        *,
        title: str,
        description: str,
        schedule_template: str,
        prompt_template: str,
        category: str = "general",
        slots: Any = (),
        deliver_default: str = "origin",
        skills: Any = (),
        tags: Any = (),
    ) -> Optional[Registration]:
        if not isinstance(key, str) or not BLUEPRINT_KEY_RE.match(key):
            sys.stderr.write(
                f"plugin worker: automation blueprint key {key!r} rejected\n"
            )
            return None
        if isinstance(slots, (str, bytes, dict)) or not isinstance(slots, (list, tuple)):
            if slots is not None:
                sys.stderr.write("plugin worker: automation blueprint slots must be a list\n")
                return None
            slot_values = []
        else:
            slot_values = list(slots)
        meta = {
            "key": key,
            "title": _json_safe(title),
            "description": _json_safe(description),
            "category": _json_safe(category),
            "schedule_template": _json_safe(schedule_template),
            "prompt_template": _json_safe(prompt_template),
            "slots": _json_safe(slot_values),
            "deliver_default": _json_safe(deliver_default),
            "skills": _json_safe(list(skills)) if isinstance(skills, (list, tuple)) else _json_safe(skills),
            "tags": _json_safe(list(tags)) if isinstance(tags, (list, tuple)) else _json_safe(tags),
        }
        if key in self._state.automation_blueprints:
            sys.stderr.write(
                f"plugin worker: automation blueprint {key!r} is already registered\n"
            )
            return None
        self._state.automation_blueprints[key] = meta
        self._state.blueprint_order.append(key)

        def dispose() -> None:
            current = self._state.automation_blueprints.get(key)
            if current is not None and current["title"] == meta["title"]:
                self._state.automation_blueprints.pop(key, None)
                if key in self._state.blueprint_order:
                    self._state.blueprint_order.remove(key)

        return Registration("automation_blueprint", key, dispose)

    def register_locale(
        self,
        lang: str,
        source: Any,
        *,
        endonym: Optional[str] = None,
        rtl: bool = False,
        surface: str = "core",
    ) -> Registration:
        """Register a language-pack layer for ``lang`` on ``core``/``tui``/``desktop``.

        ``source`` is either a (nested or flat) mapping of key -> text or a YAML file path;
        the host validates/parses path sources and merges layers key by key (last wins).
        """
        if not isinstance(lang, str):
            raise self._refuse("locale with a non-string language id")
        clean = lang.strip().lower().replace("_", "-")
        if not LOCALE_LANG_RE.match(clean):
            raise self._refuse(f"locale with invalid language id {lang!r} (expected e.g. 'pl', 'pt-br')")
        if not isinstance(surface, str) or surface not in LOCALE_SURFACES:
            raise self._refuse(
                f"locale {clean!r} for unknown surface {surface!r} (one of {', '.join(sorted(LOCALE_SURFACES))})"
            )
        if isinstance(source, Mapping):
            messages = _flatten_locale(source)
            source_path = None
        elif isinstance(source, (str, Path)):
            source_path = str(source)
            if not source_path.strip():
                raise self._refuse("locale source path is empty")
            messages = None
        else:
            raise TypeError(f"locale source must be a mapping or a path, got {type(source).__name__}")
        entry = {
            "lang": clean,
            "surface": surface,
            "messages": messages,
            "source_path": source_path,
            "endonym": endonym if isinstance(endonym, str) and endonym.strip() else None,
            "rtl": bool(rtl),
        }
        self._state.locales.append(entry)

        def dispose() -> None:
            if entry in self._state.locales:
                self._state.locales.remove(entry)

        return Registration("locale", f"{clean}.{surface}", dispose)

    def register_locale_dir(
        self,
        path: Any,
        *,
        metadata: Optional[Mapping] = None,
    ) -> List[Registration]:
        """Register every ``<lang>[.tui|.desktop].ya?ml`` file under ``path``; broken files are skipped."""
        if not isinstance(path, (str, Path)):
            raise TypeError("locale directory must be a path")
        directory = Path(path)
        handles: List[Registration] = []
        if not directory.is_dir():
            return handles
        for file in sorted(directory.iterdir()):
            if not file.is_file():
                continue
            match = LOCALE_FILE_RE.match(file.name)
            if match is None:
                continue
            surface = match.group("surface") or "core"
            lang = match.group("lang")
            if surface not in LOCALE_SURFACES:
                sys.stderr.write(
                    f"plugin worker: ignoring locale file {file.name}: unknown surface {surface!r}\n"
                )
                continue
            meta = {}
            if isinstance(metadata, Mapping):
                candidate = metadata.get(lang)
                if isinstance(candidate, Mapping):
                    meta = candidate
            try:
                handles.append(
                    self.register_locale(
                        lang,
                        file,
                        surface=surface,
                        endonym=meta.get("endonym"),
                        rtl=bool(meta.get("rtl", False)),
                    )
                )
            except Exception as exc:  # noqa: BLE001 - one bad file never disables the pack
                sys.stderr.write(f"plugin worker: locale file {file} skipped: {_bound(exc)}\n")
        return handles

    def register_session_env(
        self,
        names: Any,
        resolver: Callable[[str], Any],
    ) -> Registration:
        if isinstance(names, str):
            raw_names = [names]
        elif isinstance(names, (list, tuple, set, frozenset)):
            raw_names = list(names)
        else:
            raise self._refuse("session env names must be a list of environment variable names")
        if not raw_names or any(
            not isinstance(name, str)
            or not SESSION_ENV_NAME_RE.match(name)
            or name.upper().startswith("HERMES_")
            for name in raw_names
        ):
            raise ValueError("session env names must be valid environment variable names outside HERMES_*")
        if not callable(resolver):
            raise TypeError("session env resolver must be callable")
        clean = [str(name) for name in raw_names]
        meta = {
            "names": clean,
            "id": len(self._state.session_env),
        }
        self._state.session_env.append({"meta": meta, "resolver": resolver})
        entry = self._state.session_env[-1]

        def dispose() -> None:
            if entry in self._state.session_env:
                self._state.session_env.remove(entry)

        return Registration("session_env", ",".join(clean), dispose)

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
        _plugin_config_segments(key)
        return self._host_call(
            "get_config",
            {"plugin": self._state.plugin_key, "key": key, "default": _json_safe(default)},
        )

    def set_config(self, key: str, value: Any) -> None:
        _plugin_config_segments(key)
        self._host_call(
            "set_config",
            {"plugin": self._state.plugin_key, "key": key, "value": _json_safe(value)},
        )

    @property
    def llm(self) -> RemotePluginLlm:
        return RemotePluginLlm(self)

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
            return result if isinstance(result, str) else "[redaction-unavailable]"
        except Exception:
            return "[redaction-unavailable]"

    def has_capability(self, capability: str) -> bool:
        """True when *capability* is live for this plugin; fail closed on unknown/error."""
        if not isinstance(capability, str) or not capability.strip():
            return False
        try:
            result = self._host_call(
                "has_capability",
                {"plugin": self._state.plugin_key, "capability": capability.strip()},
            )
            return result is True
        except Exception:
            return False

    def has_plugin(self, plugin_id: str) -> bool:
        return self._runtime.has_plugin(plugin_id)

    def __getattr__(self, name: str) -> Any:
        if name.startswith("_"):
            raise AttributeError(name)
        if name in UNSUPPORTED_CTX_METHODS:
            reason = UNSUPPORTED_CTX_METHODS[name]

            def unsupported(*_args: Any, **_kwargs: Any) -> Any:
                raise PluginHostUnsupported(
                    f"ctx.{name}() cannot run in the plugin host: {reason}; "
                    "the plugin loads only with plugins.isolation: in_process"
                )

            return unsupported
        if name in SKIPPED_CTX_METHODS:
            reason = SKIPPED_CTX_METHODS[name]

            def skipped(*_args: Any, **_kwargs: Any) -> None:
                sys.stderr.write(
                    f"plugin worker: ctx.{name}() skipped ({reason})\n"
                )
                return None

            return skipped
        raise AttributeError(
            f"'RemotePluginContext' object has no attribute {name!r}; this ctx surface is not supported by "
            "the bounded external plugin worker"
        )


class RemotePluginState:
    """``ctx.state``: profile-scoped durable JSON state owned by the host."""

    def __init__(self, ctx: RemotePluginContext):
        self._ctx = ctx
        self._plugin_key = ctx._state.plugin_key

    def get(self, key: str, default: Any = None) -> Any:
        if not isinstance(key, str) or not key.strip():
            raise ValueError("plugin state key must be a non-empty string")
        return self._ctx._host_call(
            "state_get",
            {"plugin": self._plugin_key, "key": key.strip(), "default": _json_safe(default)},
        )

    def set(self, key: str, value: Any) -> None:
        if not isinstance(key, str) or not key.strip():
            raise ValueError("plugin state key must be a non-empty string")
        self._ctx._host_call(
            "state_set",
            {"plugin": self._plugin_key, "key": key.strip(), "value": _json_safe(value)},
        )

    def delete(self, key: str) -> bool:
        if not isinstance(key, str) or not key.strip():
            raise ValueError("plugin state key must be a non-empty string")
        return bool(
            self._ctx._host_call(
                "state_delete", {"plugin": self._plugin_key, "key": key.strip()}
            )
        )

    def keys(self) -> List[str]:
        value = self._ctx._host_call("state_keys", {"plugin": self._plugin_key})
        return [str(item) for item in value] if isinstance(value, list) else []

    def clear(self) -> None:
        for key in self.keys():
            self.delete(key)

    def __getitem__(self, key: str) -> Any:
        missing = object()
        value = self.get(key, missing)
        if value is missing:
            raise KeyError(key)
        return value

    def __setitem__(self, key: str, value: Any) -> None:
        self.set(key, value)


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
        self.event_subscribers: Dict[str, List[tuple]] = {}
        self.event_lock = threading.Lock()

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

    def subscribe(self, plugin_key: str, event: str, callback: Callable[..., Any]) -> None:
        with self.event_lock:
            self.event_subscribers.setdefault(event, []).append((plugin_key, callback))

    def dispatch_event(self, event: str, payload: Dict[str, Any]) -> int:
        with self.event_lock:
            subscribers = list(self.event_subscribers.get(event, []))
        for _owner, callback in subscribers:
            try:
                _await_if_needed(callback(**payload))
            except Exception as exc:  # noqa: BLE001 - subscriber failures are isolated
                sys.stderr.write(f"plugin worker: event subscriber failed: {_bound(exc)}\n")
        return len(subscribers)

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
                type_name = str(error.get("type") or "")
                message = str(error.get("message") or "host request failed")
                if type_name == "PluginLlmTrustError":
                    raise PluginLlmTrustError(message)
                if type_name == "ValueError":
                    raise ValueError(message)
                if type_name == "PermissionError":
                    raise PermissionError(message)
                if type_name == "TimeoutError":
                    raise TimeoutError(message)
                if type_name == "RuntimeError":
                    raise RuntimeError(message)
                raise PluginHostError(message)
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
            elif method == "provider_call":
                result = self.op_provider_call(params, request_id)
            elif method == "tool_deadline":
                result = self.op_tool_deadline(params)
            elif method == "cli_command":
                result = self.op_cli_command(params, request_id)
            elif method == "session_env":
                result = self.op_session_env(params)
            elif method == "render_section":
                result = self.op_render_section(params)
            elif method == "emit_event":
                result = self.op_emit_event(params)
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
        import_root = path
        if path.is_dir() and path.name.endswith((".dist-info", ".egg-info")):
            import_root = path.parent
        if import_root.is_dir() and str(import_root) not in sys.path:
            sys.path.insert(0, str(import_root))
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
            "object_providers": [
                state.object_providers[key]["descriptor"]
                for key in state.object_provider_order
                if key in state.object_providers
            ],
            "auxiliary_tasks": [
                state.auxiliary_tasks[name]
                for name in state.auxiliary_task_order
                if name in state.auxiliary_tasks
            ],
            "sections": [state.sections[name]["meta"] for name in state.section_order if name in state.sections],
            "cli_commands": [state.cli_commands[name]["meta"] for name in state.cli_command_order if name in state.cli_commands],
            "automation_blueprints": [
                state.automation_blueprints[name]
                for name in state.blueprint_order
                if name in state.automation_blueprints
            ],
            "session_env": [
                entry["meta"] for entry in list(state.session_env)
            ],
            "locales": list(state.locales),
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

    def op_tool_deadline(self, params: Dict[str, Any]) -> Any:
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
        declare = entry.get("deadline_floor")
        if declare is None:
            return {"seconds": None}
        try:
            value = _await_if_needed(declare(arguments)) if callable(declare) else declare
            if isinstance(value, bool) or value is None:
                return {"seconds": None}
            seconds = float(value)
        except BaseException as exc:  # noqa: BLE001 - a bad declaration degrades to no floor
            sys.stderr.write(f"plugin worker: deadline_floor failed: {_bound(exc)}\n")
            return {"seconds": None}
        if not math.isfinite(seconds) or seconds <= 0 or seconds > 86_400:
            return {"seconds": None}
        return {"seconds": seconds}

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

    def op_cli_command(self, params: Dict[str, Any], request_id: Any) -> Any:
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
            entry = None if state is None else state.cli_commands.get(command_name)
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        if entry is None:
            raise PluginHostError(f"plugin CLI command {command_name!r} is not registered")
        handler = entry.get("handler")
        if not callable(handler):
            raise PluginHostError(
                f"plugin CLI command {command_name!r} has no portable handler_fn; register setup_fn and handler_fn to execute it through the host"
            )
        try:
            try:
                value = handler(raw_args)
            except TypeError:
                value = handler(args=raw_args)
            value = _await_if_needed(value)
        except BaseException as exc:  # noqa: BLE001
            raise PluginHostError(f"CLI command execution failed: {type(exc).__name__}: {_bound(str(exc))}") from exc
        if value is None:
            return None
        if isinstance(value, str):
            return value
        return _json_safe(value)

    def op_render_section(self, params: Dict[str, Any]) -> Any:
        plugin_key = str(params.get("plugin") or "")
        section_id = str(params.get("section") or "")
        session_info = params.get("session_info")
        if not isinstance(session_info, dict):
            session_info = {}
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            entry = None if state is None else state.sections.get(section_id)
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        if entry is None:
            raise PluginHostError(f"plugin section {section_id!r} is not registered")
        content = entry.get("content")
        if callable(content):
            try:
                content = _await_if_needed(content(dict(session_info)))
            except BaseException as exc:  # noqa: BLE001
                raise PluginHostError(
                    f"system prompt section failed: {type(exc).__name__}: {_bound(str(exc))}"
                ) from exc
        if not isinstance(content, str):
            raise PluginHostError("system prompt section callable must return a string")
        return {"content": content}

    def op_session_env(self, params: Dict[str, Any]) -> Any:
        plugin_key = str(params.get("plugin") or "")
        session_id = str(params.get("session_id") or "")
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            entries = [] if state is None else list(state.session_env)
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        values: Dict[str, Any] = {}
        for entry in entries:
            names = set(entry["meta"]["names"])
            try:
                resolved = _await_if_needed(entry["resolver"](session_id))
            except BaseException as exc:  # noqa: BLE001 - resolver failures isolate to nothing
                sys.stderr.write(f"plugin worker: session env resolver failed: {_bound(exc)}\n")
                continue
            if not isinstance(resolved, dict):
                continue
            for key, value in resolved.items():
                if not isinstance(key, str) or key not in names:
                    continue
                if value is None or isinstance(value, str):
                    values[key] = value
        return {"values": values}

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

    def op_provider_call(self, params: Dict[str, Any], request_id: Any) -> Any:
        if self.was_cancelled(request_id):
            raise PluginHostError("cancelled")
        plugin_key = str(params.get("plugin") or "")
        kind = str(params.get("kind") or "")
        name = str(params.get("name") or "")
        method = str(params.get("method") or "")
        args = params.get("args")
        kwargs = params.get("kwargs")
        if not isinstance(args, list):
            args = []
        if not isinstance(kwargs, dict):
            kwargs = {}
        with self.state_lock:
            state = self.plugins.get(plugin_key)
            entry = None if state is None else state.object_providers.get((kind, name))
            provider = None if entry is None else entry["object"]
        if state is None:
            raise PluginHostError(f"plugin {plugin_key!r} is not loaded")
        if provider is None:
            raise PluginHostError(f"plugin {kind} provider {name!r} is not registered")
        target = getattr(provider, method, None)
        if not callable(target):
            raise PluginHostError(f"provider {name!r} has no callable method {method!r}")
        if method == "stream":
            # Plugin PCM streaming yields raw bytes chunks over the JSON protocol as base64,
            # bounded by the host's 16 MiB per-sentence cap (upstream `streaming.py::_capped`).
            try:
                value = _await_if_needed(target(*args, **kwargs))
                if isinstance(value, (str, bytes, bytearray, dict)) or not hasattr(value, "__iter__"):
                    return _json_safe(value)
                chunks: List[str] = []
                total = 0
                for chunk in value:
                    if not isinstance(chunk, (bytes, bytearray, memoryview)):
                        raise PluginHostError("TTS stream yielded a non-bytes chunk")
                    data = bytes(chunk)
                    total += len(data)
                    if total > 16 * 1024 * 1024:
                        raise PluginHostError("TTS stream exceeded the 16 MiB per-sentence cap")
                    chunks.append(base64.b64encode(data).decode("ascii"))
                return {"chunks": chunks}
            except BaseException as exc:  # noqa: BLE001 - plugin code is untrusted
                raise PluginHostError(
                    f"Provider method failed: {type(exc).__name__}: {_bound(str(exc))}"
                ) from exc
        try:
            value = _await_if_needed(target(*args, **kwargs))
        except BaseException as exc:  # noqa: BLE001 - plugin code is untrusted
            raise PluginHostError(
                f"Provider method failed: {type(exc).__name__}: {_bound(str(exc))}"
            ) from exc
        return _json_safe(value)

    def op_emit_event(self, params: Dict[str, Any]) -> Dict[str, Any]:
        event = params.get("event")
        payload = params.get("payload")
        if not isinstance(event, str) or not event.strip():
            raise PluginHostError("emit_event requires an event name")
        if not isinstance(payload, dict):
            payload = {}
        count = self.dispatch_event(event.strip(), _json_safe(payload))
        return {"count": count}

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
        with self.event_lock:
            for event, entries in list(self.event_subscribers.items()):
                remaining = [entry for entry in entries if entry[0] != plugin_key]
                if remaining:
                    self.event_subscribers[event] = remaining
                else:
                    self.event_subscribers.pop(event, None)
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
