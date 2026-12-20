#!/usr/bin/env python3
"""Minimal fake LSP server for Rust hermes-tools tests.

Modes:
  errors       publish one error + one warning on every open/change
  by_content   publish one error at the first line containing "bad" (clean otherwise)
  silent       never publish and reject textDocument/diagnostic (timeout path)
  pull         publish nothing; answer textDocument/diagnostic with one error
"""
import json
import os
import sys
import time


def read_message():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.rstrip(b"\r\n")
        if not line:
            break
        key, _, value = line.decode("ascii").partition(":")
        headers[key.strip().lower()] = value.strip()
    n = int(headers.get("content-length", "0"))
    if n <= 0:
        return None
    return json.loads(sys.stdin.buffer.read(n).decode("utf-8"))


def write_message(message):
    body = json.dumps(message, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode("ascii"))
    sys.stdout.buffer.write(body)
    sys.stdout.buffer.flush()


def trace(line):
    path = os.environ.get("FAKE_LSP_TRACE")
    if path:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def error_diag(line=0, message="synthetic error from fake-lsp"):
    return {
        "range": {
            "start": {"line": line, "character": 0},
            "end": {"line": line, "character": 5},
        },
        "severity": 1,
        "code": "FAKE001",
        "source": "fake-lsp",
        "message": message,
    }


def warning_diag():
    return {
        "range": {
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1},
        },
        "severity": 2,
        "code": "FAKEW001",
        "source": "fake-lsp",
        "message": "synthetic warning",
    }


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("FAKE_LSP_MODE", "by_content")
    if mode == "sleep-init":
        time.sleep(float(os.environ.get("FAKE_LSP_INIT_DELAY", "5")))
    documents = {}
    while True:
        message = read_message()
        if message is None:
            return 0
        method = message.get("method")
        request_id = message.get("id")
        if method == "initialize":
            trace("initialize")
            if mode == "sleep-init":
                # already slept; answer now
                pass
            write_message(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {
                        "capabilities": {
                            "textDocumentSync": 1,
                            "diagnosticProvider": {
                                "interFileDependencies": False,
                                "workspaceDiagnostics": False,
                            },
                        },
                        "serverInfo": {"name": "fake-lsp", "version": "0.1"},
                    },
                }
            )
            continue
        if method == "initialized":
            trace("initialized")
            continue
        if method in ("workspace/didChangeWatchedFiles", "workspace/didChangeConfiguration", "textDocument/didSave"):
            continue
        if method in ("textDocument/didOpen", "textDocument/didChange"):
            params = message.get("params") or {}
            td = params.get("textDocument") or {}
            uri = td.get("uri", "")
            version = td.get("version", 0)
            if method == "textDocument/didOpen":
                text = td.get("text", "")
            else:
                changes = params.get("contentChanges") or [{}]
                text = changes[-1].get("text", "")
            documents[uri] = (text, version)
            if mode == "silent":
                continue
            if mode == "pull":
                # Pull-only server: stay silent until textDocument/diagnostic asks.
                continue
            if mode == "errors":
                diagnostics = [error_diag(), warning_diag()]
            elif mode == "by_content":
                diagnostics = []
                if "bad" in text:
                    for index, line in enumerate(text.splitlines()):
                        if "bad" in line:
                            diagnostics.append(error_diag(index, "bad line"))
                            break
            else:
                diagnostics = []
            write_message(
                {
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "version": version, "diagnostics": diagnostics},
                }
            )
            continue
        if method == "textDocument/diagnostic":
            if mode in ("silent", "errors", "by_content"):
                write_message(
                    {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "error": {"code": -32601, "message": "method not found"},
                    }
                )
                continue
            uri = ((message.get("params") or {}).get("textDocument") or {}).get("uri", "")
            diagnostics = [error_diag()] if mode == "pull" else []
            write_message(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": {"kind": "full", "items": diagnostics},
                }
            )
            continue
        if method == "shutdown":
            write_message({"jsonrpc": "2.0", "id": request_id, "result": None})
            continue
        if method == "exit":
            return 0
        if request_id is not None:
            write_message(
                {
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {"code": -32601, "message": f"method not found: {method}"},
                }
            )


if __name__ == "__main__":
    sys.exit(main())
