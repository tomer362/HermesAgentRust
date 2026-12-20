#!/usr/bin/env python3
"""Minimal fake MCP stdio server for Rust hermes-tools tests.

Newline-delimited JSON-RPC 2.0. Behaviour is selected through environment variables:
  FAKE_MCP_MODE=prompts_only | hang_init | bad_frame | endless_cursor | huge_frame
  FAKE_MCP_PAGES=2        split tools/list over two pages
  FAKE_MCP_TRACE=<path>   append every received request as one JSON line
"""
import json
import os
import sys
import time


def write(message):
    line = json.dumps(message, separators=(",", ":")).encode("utf-8") + b"\n"
    sys.stdout.buffer.write(line)
    sys.stdout.buffer.flush()


def trace(message):
    path = os.environ.get("FAKE_MCP_TRACE")
    if not path:
        return
    try:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(message, separators=(",", ":")) + "\n")
    except OSError:
        pass


TOOLS = [
    {
        "name": "echo",
        "description": "Echo text back",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string", "description": "Text to echo"}},
            "required": ["text"],
        },
        "annotations": {"readOnlyHint": True},
    },
    {
        "name": "fail",
        "description": "Return an MCP error result",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "env",
        "description": "Report child environment and cwd",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "slow",
        "description": "Never answer before the test timeout",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "structured",
        "description": "Return structured content",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "required": [],
        },
    },
    {
        "name": "crash",
        "description": "Exit without replying",
        "inputSchema": {"type": "object", "properties": {}},
    },
]


def list_page(cursor):
    mode = os.environ.get("FAKE_MCP_MODE", "")
    if mode == "endless_cursor":
        index = int(cursor or "0")
        count = index + 1
        return {
            "tools": [
                {
                    "name": f"page_tool_{index}",
                    "description": "A paginated tool",
                    "inputSchema": {"type": "object", "properties": {}},
                }
            ],
            "nextCursor": str(index + 1),
        }
    pages = int(os.environ.get("FAKE_MCP_PAGES", "1"))
    if pages > 1:
        if not cursor:
            return {"tools": TOOLS[:2], "nextCursor": "page2"}
        if cursor == "page2":
            return {"tools": TOOLS[2:]}
        return {"tools": []}
    return {"tools": TOOLS}


def handle(message):
    method = message.get("method")
    msg_id = message.get("id")
    params = message.get("params") or {}
    if method == "notifications/initialized":
        return
    if method is None:
        return
    if msg_id is None:
        return
    mode = os.environ.get("FAKE_MCP_MODE", "")
    if method == "initialize":
        if mode == "hang_init":
            time.sleep(30)
            return
        if mode == "bad_frame":
            sys.stdout.buffer.write(b"this is not json\n")
            sys.stdout.buffer.flush()
            return
        if mode == "huge_frame":
            sys.stdout.buffer.write(b"{" + b"x" * (5 * 1024 * 1024) + b"}\n")
            sys.stdout.buffer.flush()
            return
        capabilities = {"tools": {"listChanged": True}}
        if mode == "prompts_only":
            capabilities = {"prompts": {}}
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "protocolVersion": params.get("protocolVersion", "2025-03-26"),
                    "capabilities": capabilities,
                    "serverInfo": {"name": "fake-mcp", "version": "0.1.0"},
                },
            }
        )
        return
    if method == "ping":
        write({"jsonrpc": "2.0", "id": msg_id, "result": {}})
        return
    if method == "tools/list":
        write({"jsonrpc": "2.0", "id": msg_id, "result": list_page(params.get("cursor"))})
        return
    if method == "tools/call":
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "crash":
            os._exit(1)
        if name == "slow":
            time.sleep(10)
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {"content": [{"type": "text", "text": "late"}]},
                }
            )
            return
        if name == "fail":
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [{"type": "text", "text": "boom token=supersecret"}],
                        "isError": True,
                    },
                }
            )
            return
        if name == "structured":
            payload = {"items": [1, 2, 3]}
            write(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "info", "data": "before result"},
                }
            )
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "structuredContent": payload,
                        "meta": {"com.example/vendor": "keep"},
                    },
                }
            )
            return
        if name == "env":
            payload = {
                "FAKE_CHILD_ENV": os.environ.get("FAKE_CHILD_ENV"),
                "SECRET_PARENT": os.environ.get("SECRET_PARENT"),
                "OPT_UNSET": os.environ.get("OPT_UNSET"),
                "CWD": os.getcwd(),
            }
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {"content": [{"type": "text", "text": json.dumps(payload)}]},
                }
            )
            return
        if name == "echo":
            text = arguments.get("text", "")
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {"content": [{"type": "text", "text": f"echo:{text}"}]},
                }
            )
            return
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "error": {"code": -32602, "message": f"unknown tool: {name}"},
            }
        )
        return
    write(
        {
            "jsonrpc": "2.0",
            "id": msg_id,
            "error": {"code": -32601, "message": f"Method not found: {method}"},
        }
    )


def main():
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return
        text = line.decode("utf-8", errors="replace").strip()
        if not text:
            continue
        try:
            message = json.loads(text)
        except ValueError:
            continue
        trace(message)
        try:
            handle(message)
        except BrokenPipeError:
            return


if __name__ == "__main__":
    main()
