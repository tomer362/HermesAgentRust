"""Fake bounded plugin worker used by the Rust plugin-host integration tests.

Usage: python3 -I -u fake_worker.py <mode>

Speaks the host's newline-delimited JSON protocol. Modes make protocol edge cases
(handshake rejection, crash, stall/cancel, hooks, env probing) deterministic without
needing a real plugin file.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import time

MODE = sys.argv[1] if len(sys.argv) > 1 else "normal"
PID_FILE = sys.argv[2] if len(sys.argv) > 2 else ""
WRITE_LOCK = threading.Lock()
CANCELLED = set()
CANCEL_LOCK = threading.Lock()
PLUGINS = {}
TOOLS = {
    "fake_echo": {
        "name": "fake_echo",
        "toolset": "fake",
        "description": "Echo from the fake worker",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}},
        "effect": "read_only",
        "requires_approval": False,
        "read_only": True,
        "override": False,
    },
    "fake_crash": {
        "name": "fake_crash",
        "toolset": "fake",
        "description": "Exit the worker process",
        "parameters": {"type": "object", "properties": {}},
        "effect": "external",
        "requires_approval": False,
        "read_only": False,
        "override": False,
    },
    "fake_slow": {
        "name": "fake_slow",
        "toolset": "fake",
        "description": "Block until cancelled or killed",
        "parameters": {"type": "object", "properties": {}},
        "effect": "read_only",
        "requires_approval": False,
        "read_only": True,
        "override": False,
    },
    "env_probe": {
        "name": "env_probe",
        "toolset": "fake",
        "description": "Return worker environment keys and declared value",
        "parameters": {"type": "object", "properties": {}},
        "effect": "read_only",
        "requires_approval": False,
        "read_only": True,
        "override": False,
    },
}


def send(message):
    data = (json.dumps(message, separators=(",", ":")) + "\n").encode("utf-8")
    with WRITE_LOCK:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()


def reply(request_id, result=None, error=None):
    if error is not None:
        send({"id": request_id, "error": error})
    else:
        send({"id": request_id, "result": result})


def handle_invoke(request_id, params):
    plugin = params.get("plugin")
    tool = params.get("tool")
    args = params.get("args") or {}
    if plugin not in PLUGINS:
        reply(request_id, error={"type": "PluginHostError", "message": f"plugin {plugin!r} is not loaded"})
        return
    if tool == "fake_crash":
        os._exit(7)
    if tool == "fake_slow":
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            with CANCEL_LOCK:
                if request_id in CANCELLED:
                    CANCELLED.discard(request_id)
                    reply(request_id, error={"type": "PluginHostError", "message": "cancelled"})
                    return
            time.sleep(0.01)
        reply(request_id, error={"type": "PluginHostError", "message": "slow finished"})
        return
    if tool == "env_probe":
        reply(
            request_id,
            result=json.dumps(
                {
                    "keys": sorted(os.environ.keys()),
                    "declared": os.environ.get("DECLARED_PLUGIN_KEY"),
                }
            ),
        )
        return
    reply(request_id, result=json.dumps({"pid": os.getpid(), "text": args.get("text", ""), "tool": tool}))


def handle_hook(request_id, params):
    hook = params.get("hook")
    if MODE == "hook_slow":
        time.sleep(5)
        reply(request_id, result={"results": [], "errors": []})
        return
    if MODE == "hook_delayed":
        time.sleep(0.25)
        reply(request_id, result={"results": [{"delayed": True}], "errors": []})
        return
    if MODE == "hook_raise":
        reply(
            request_id,
            result={
                "results": [],
                "errors": [{"type": "RuntimeError", "message": "hook exploded"}],
            },
        )
        return
    if hook == "post_tool_call":
        payload = params.get("payload") or {}
        reply(request_id, result={"results": [{"seen": payload.get("tool_name")}], "errors": []})
    elif hook == "fetch_account_usage":
        payload = params.get("payload") or {}
        provider = payload.get("provider")
        if provider == "plugin-silent":
            reply(request_id, result={"results": [], "errors": []})
        else:
            reply(
                request_id,
                result={
                    "results": [
                        {
                            "provider": provider,
                            "source": "plugin_usage_api",
                            "title": "Plugin limits",
                            "plan": "Pro",
                            "windows": [
                                {
                                    "label": "Weekly",
                                    "used_percent": 42.0,
                                    "scope": "account",
                                }
                            ],
                            "details": ["Plugin detail"],
                        }
                    ],
                    "errors": [],
                },
            )
    else:
        reply(request_id, result={"results": [], "errors": []})


def handle(request_id, method, params):
    try:
        if method == "hello":
            if MODE == "handshake_silent":
                time.sleep(30)
                return
            if MODE == "handshake_wrong":
                reply(request_id, result={"protocol": 99, "pid": os.getpid()})
                return
            reply(request_id, result={"protocol": 1, "pid": os.getpid(), "python": "fake"})
        elif method == "ping":
            reply(request_id, result={"pong": True, "pid": os.getpid()})
        elif method == "load":
            if MODE == "load_slow":
                time.sleep(30)
                return
            if MODE == "load_delayed":
                time.sleep(0.25)
            if MODE == "load_slow_child":
                child = subprocess.Popen(
                    [sys.executable, "-c", "import time; time.sleep(30)"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                if PID_FILE:
                    with open(PID_FILE, "w", encoding="utf-8") as handle:
                        handle.write(str(child.pid))
                time.sleep(30)
                return
            if MODE == "stderr_fail":
                sys.stderr.write("sk-ant-super-secret-value\n")
                sys.stderr.flush()
                os._exit(2)
            key = params.get("plugin_key")
            PLUGINS[key] = params
            tools = [TOOLS[name] for name in ("fake_echo", "fake_crash", "fake_slow", "env_probe")]
            hooks = ["post_tool_call", "pre_tool_call", "fetch_account_usage"]
            reply(request_id, result={"module": "fake", "tools": tools, "hooks": hooks})
        elif method == "invoke":
            handle_invoke(request_id, params)
        elif method == "hook":
            handle_hook(request_id, params)
        elif method == "unload":
            PLUGINS.pop(params.get("plugin_key"), None)
            reply(request_id, result={"errors": []})
        elif method == "shutdown":
            reply(request_id, result={"ok": True})
            os._exit(0)
        else:
            reply(request_id, error={"type": "PluginHostError", "message": f"unknown method {method}"})
    except Exception as exc:  # pragma: no cover - test helper
        reply(request_id, error={"type": type(exc).__name__, "message": str(exc)})


def main():
    for line in sys.stdin.buffer:
        if not line.strip():
            continue
        try:
            message = json.loads(line)
        except Exception:
            continue
        method = message.get("method")
        request_id = message.get("id")
        params = message.get("params") or {}
        if request_id is None:
            if method == "cancel":
                with CANCEL_LOCK:
                    CANCELLED.add(params.get("id"))
            continue
        # hello/load/shutdown are synchronous; invoke/hook run on daemon threads so the
        # read loop keeps serving cancel notifications.
        if method in {"hello", "load", "shutdown"}:
            handle(request_id, method, params)
        else:
            threading.Thread(
                target=handle, args=(request_id, method, params), daemon=True
            ).start()


if __name__ == "__main__":
    main()
