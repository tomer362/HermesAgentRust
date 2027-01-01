#!/usr/bin/env python3
"""Minimal fake MCP stdio server for Rust hermes-tools tests.

Newline-delimited JSON-RPC 2.0. Behaviour is selected through environment variables:
  FAKE_MCP_MODE=prompts_only | full | interactive | dynamic | hang_init | bad_frame |
                 endless_cursor | huge_frame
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


DYNAMIC_STATE = {"triggered": 0}
INTERACTIVE_TOOLS = [
    {
        "name": "sample",
        "description": "Ask the client for a sampling response",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "elicit",
        "description": "Ask the client for an elicitation response",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "unsupported",
        "description": "Ask the client an unsupported request method",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "progress",
        "description": "Emit bounded progress notifications before replying",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True},
    },
]
DYNAMIC_TOOLS = [
    {
        "name": "trigger",
        "description": "Trigger a tools/list_changed notification",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "crash",
        "description": "Exit without replying",
        "inputSchema": {"type": "object", "properties": {}},
    },
]


def list_page(cursor):
    mode = os.environ.get("FAKE_MCP_MODE", "")
    if mode == "dynamic":
        tools = list(DYNAMIC_TOOLS)
        if DYNAMIC_STATE["triggered"] > 0:
            tools.append(
                {
                    "name": "dynamic_tool",
                    "description": "Appeared after list_changed",
                    "inputSchema": {"type": "object", "properties": {}},
                }
            )
        return {"tools": tools, "ttlMs": 60000, "cacheScope": "private"}
    if mode == "events":
        return {
            "tools": TOOLS
            + [
                {
                    "name": "emit_resource_updated",
                    "description": "Emit a resources/updated notification",
                    "inputSchema": {"type": "object", "properties": {}},
                }
            ]
        }
    if mode == "interactive":
        return {"tools": INTERACTIVE_TOOLS + TOOLS}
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


def read_rpc_response(expected_id):
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        text = line.decode("utf-8", errors="replace").strip()
        if not text:
            continue
        try:
            message = json.loads(text)
        except ValueError:
            continue
        trace(message)
        if message.get("id") == expected_id:
            return message
        if message.get("method") == "notifications/initialized":
            continue


def server_request(msg_id, method, params):
    write({"jsonrpc": "2.0", "id": msg_id, "method": method, "params": params})
    return read_rpc_response(msg_id)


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
        elif mode == "full":
            capabilities = {
                "tools": {"listChanged": True},
                "resources": {"listChanged": True, "subscribe": True},
                "prompts": {"listChanged": True},
            }
        elif mode == "events":
            capabilities = {
                "tools": {},
                "resources": {"listChanged": True, "subscribe": True},
                "prompts": {},
            }
        elif mode == "dynamic":
            capabilities = {"tools": {"listChanged": True}}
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
        ping_mode = os.environ.get("FAKE_MCP_PING_MODE", "")
        if ping_mode == "unsupported":
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "error": {"code": -32601, "message": "Method not found: ping"},
                }
            )
            return
        if ping_mode == "error":
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "error": {"code": -32000, "message": "ping failed"},
                }
            )
            return
        write({"jsonrpc": "2.0", "id": msg_id, "result": {}})
        return
    if method == "events/list":
        if os.environ.get("FAKE_MCP_EVENTS_ENDLESS") == "1":
            cursor = params.get("cursor") or "0"
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "events": [{"name": f"event{int(cursor) + 1}"}],
                        "nextCursor": str(int(cursor) + 1),
                    },
                }
            )
            return
        cursor = params.get("cursor")
        if not cursor:
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "events": [
                            {
                                "name": "feed.emission.created",
                                "description": "Emission created",
                                "inputSchema": {"type": "object"},
                            }
                        ],
                        "nextCursor": "events-page-2",
                    },
                }
            )
            return
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {"events": [{"name": "feed.second"}]},
            }
        )
        return
    if method == "events/subscribe":
        if os.environ.get("FAKE_MCP_EVENTS_REFUSE") == "1":
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "error": {"code": -32024, "message": "forbidden"},
                }
            )
            return
        if os.environ.get("FAKE_MCP_EVENTS_FAIL") == "1":
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "error": {
                        "code": -32027,
                        "message": "CallbackEndpointError",
                        "data": {"reason": "timeout"},
                    },
                }
            )
            return
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "id": "sub_1",
                    "refreshBefore": "2030-01-01T00:00:00Z",
                    "cursor": None,
                },
            }
        )
        return
    if method == "events/unsubscribe":
        write({"jsonrpc": "2.0", "id": msg_id, "result": {}})
        return
    if method in ("resources/subscribe", "resources/unsubscribe"):
        write({"jsonrpc": "2.0", "id": msg_id, "result": {}})
        return
    if method == "tools/list":
        write({"jsonrpc": "2.0", "id": msg_id, "result": list_page(params.get("cursor"))})
        return
    if method == "tools/call":
        name = params.get("name")
        arguments = params.get("arguments") or {}
        if name == "trigger":
            DYNAMIC_STATE["triggered"] += 1
            write({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [
                            {"type": "text", "text": f"triggered:{DYNAMIC_STATE['triggered']}"}
                        ]
                    },
                }
            )
            return
        if name == "progress":
            meta = params.get("_meta") or {}
            token = meta.get("progressToken")
            if token is not None:
                write(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": token,
                            "progress": 1,
                            "total": 2,
                            "message": "stage one token=secret-value",
                        },
                    }
                )
                write(
                    {
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": token,
                            "progress": 2,
                            "total": 2,
                            "message": "stage two",
                        },
                    }
                )
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [{"type": "text", "text": "progressed"}]
                    },
                }
            )
            return
        if name == "sample":
            sample_params = {
                "messages": [
                    {"role": "user", "content": {"type": "text", "text": "hello <b>world</b>"}}
                ],
                "modelPreferences": {"hints": [{"name": "fake-model"}]},
                "maxTokens": 50,
                "systemPrompt": "be nice",
            }
            if os.environ.get("FAKE_MCP_SAMPLE_TOOLS") == "1":
                sample_params["tools"] = [
                    {
                        "name": "get_weather",
                        "description": "Look up weather for a city",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"city": {"type": "string"}},
                            "required": ["city"],
                        },
                    }
                ]
            response = server_request(
                9000,
                "sampling/createMessage",
                sample_params,
            )
            if not response or "error" in response:
                error = (response or {}).get("error", {})
                write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "content": [
                                {
                                    "type": "text",
                                    "text": f"sample-error:{error.get('code')}:{error.get('message')}",
                                }
                            ],
                            "isError": True,
                        },
                    }
                )
                return
            result = response.get("result", {})
            content = result.get("content", {})
            if isinstance(content, dict):
                content_text = content.get("text", "")
            else:
                content_text = json.dumps(content)
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [
                            {
                                "type": "text",
                                "text": f"sampled:{result.get('role')}:{result.get('model')}:{content_text}",
                            }
                        ]
                    },
                }
            )
            return
        if name == "elicit":
            response = server_request(
                9001,
                "elicitation/create",
                {
                    "mode": "form",
                    "message": "Approve access? token=secret-value",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"approved": {"type": "boolean", "description": "Approve"}},
                        "required": ["approved"],
                    },
                },
            )
            if not response or "error" in response:
                error = (response or {}).get("error", {})
                write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "content": [
                                {
                                    "type": "text",
                                    "text": f"elicit-error:{error.get('code')}",
                                }
                            ],
                            "isError": True,
                        },
                    }
                )
                return
            result = response.get("result", {})
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [
                            {
                                "type": "text",
                                "text": f"elicited:{result.get('action')}:{json.dumps(result.get('content', {}), sort_keys=True)}",
                            }
                        ]
                    },
                }
            )
            return
        if name == "unsupported":
            response = server_request(9002, "unknown/method", {})
            error = (response or {}).get("error", {})
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "content": [
                            {
                                "type": "text",
                                "text": f"unsupported-error:{error.get('code')}",
                            }
                        ]
                    },
                }
            )
            return
        if name == "crash":
            delete_path = os.environ.get("FAKE_MCP_DELETE_ON_CRASH")
            if delete_path:
                try:
                    os.remove(delete_path)
                except OSError:
                    pass
            os._exit(1)
        if name == "emit_resource_updated":
            write(
                {
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": {"uri": "files://readme"},
                }
            )
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {"content": [{"type": "text", "text": "updated"}]},
                }
            )
            return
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
    if method == "resources/list":
        cursor = params.get("cursor")
        if not cursor:
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "resources": [
                            {
                                "uri": "files://readme",
                                "name": "readme",
                                "description": "Project readme\U000E0069",
                                "mimeType": "text/plain",
                            }
                        ],
                        "nextCursor": "res-page-2",
                    },
                }
            )
            return
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "resources": [
                        {
                            "uri": "blob://data.bin",
                            "name": "data",
                            "mimeType": "application/octet-stream",
                        }
                    ]
                },
            }
        )
        return
    if method == "resources/read":
        uri = params.get("uri")
        if uri == "blob://data.bin":
            contents = [
                {
                    "uri": uri,
                    "mimeType": "application/octet-stream",
                    "blob": "aGVsbG8=",
                }
            ]
        else:
            contents = [
                {
                    "uri": uri,
                    "mimeType": "text/plain",
                    "text": f"content of {uri}",
                }
            ]
        write({"jsonrpc": "2.0", "id": msg_id, "result": {"contents": contents}})
        return
    if method == "prompts/list":
        cursor = params.get("cursor")
        if not cursor:
            write(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "prompts": [
                            {
                                "name": "greet",
                                "description": "Greeting prompt\U000E0069",
                                "arguments": [
                                    {
                                        "name": "who",
                                        "description": "Who to greet",
                                        "required": True,
                                    }
                                ],
                            }
                        ],
                        "nextCursor": "prompt-page-2",
                    },
                }
            )
            return
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "prompts": [
                        {"name": "farewell", "description": "Farewell prompt", "arguments": []}
                    ]
                },
            }
        )
        return
    if method == "prompts/get":
        name = params.get("name")
        arguments = params.get("arguments") or {}
        who = arguments.get("who", "world")
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "description": f"Prompt {name}",
                    "messages": [
                        {
                            "role": "user",
                            "content": {
                                "type": "text",
                                "text": f"Hello {who}\U000E0069 from {name}",
                            },
                        }
                    ],
                },
            }
        )
        return
    if method == "tools/list" and mode == "dynamic":
        write(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": list_page(params.get("cursor")),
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
