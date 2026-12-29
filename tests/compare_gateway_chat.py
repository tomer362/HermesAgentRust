"""Compare buffered and native provider SSE and streamed approval answers with pinned Python."""

import argparse
import json
import os
from pathlib import Path
import sqlite3
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError
from urllib.request import Request, urlopen

from compare_scripted_turn import UPSTREAM, check_equal, profile_system_prompt
from compare_write_file import reference_env

KEY = "synthetic-gateway-key-32-characters"
PROFILE = "gateway-coder"
MODEL = "profile-model"
PROMPT = "Say hello"
ANSWER = "Hello from provider"
STREAM_PROMPT = "Stream me"
STREAM_MODEL = "streamed-client-label"
SOUL = "Persona: answer clearly and briefly."
PROFILE_SYSTEM = profile_system_prompt(SOUL, MODEL, "api_server")
# Earlier comparisons check text-only turns, so the Rust profile disables the default tools.
NO_TOOLS = "platform_toolsets:\n  api_server: []\n"
REFERENCE = r"""
import asyncio
import json
import sys
from types import MethodType
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from gateway.config import PlatformConfig
from gateway.platforms.api_server import APIServerAdapter

key, profile, model, prompt = json.loads(sys.argv[1])
adapter = APIServerAdapter(PlatformConfig(enabled=True, extra={"key": key}))
adapter._model_name = model

async def implicit(self, request, session_id):
    return session_id, None

def select_route(self, body, **kwargs):
    return None, {}, None

async def run_agent(self, **kwargs):
    return ({"final_response": "Hello from provider", "completed": True,
             "session_id": kwargs["session_id"]},
            {"input_tokens": 15, "output_tokens": 5, "total_tokens": 20})

async def run_idempotent(self, request, body, compute, **kwargs):
    return await compute(), None

async def no_session_store(self):
    return None

def synthetic_stream(self, stream_q, on_done=None, **kwargs):
    async def produce():
        stream_q.put_nowait("Stream ")
        stream_q.put_nowait("answer")
        return ({"final_response": "Stream answer", "completed": True,
                 "session_id": kwargs["session_id"]},
                    {"input_tokens": 15, "output_tokens": 5, "total_tokens": 20})
    task = asyncio.create_task(produce())
    def done(future):
        if on_done is not None:
            on_done(future)
        stream_q.put_nowait(None)
    task.add_done_callback(done)
    return task, [None]

adapter._implicit_chat_session = MethodType(implicit, adapter)
adapter._select_request_route = MethodType(select_route, adapter)
adapter._run_agent = MethodType(run_agent, adapter)
adapter._run_idempotent = MethodType(run_idempotent, adapter)
adapter._ensure_store_async = MethodType(no_session_store, adapter)
adapter._spawn_stream_agent = MethodType(synthetic_stream, adapter)
app = web.Application()
app.router.add_post("/v1/chat/completions", adapter._handle_chat_completions)

async def main():
    async with TestClient(TestServer(app)) as client:
        body = {"model": model, "messages": [{"role": "user", "content": prompt}]}
        unauthorized = await client.post("/v1/chat/completions", json=body)
        denied = [unauthorized.status, await unauthorized.json()]
        authorized = await client.post("/v1/chat/completions", json=body,
                                       headers={"Authorization": f"Bearer {key}"})
        result = [authorized.status, await authorized.json()]
        continued = await client.post("/v1/chat/completions",
            json={"model": model, "messages": [{"role": "user", "content": "Follow up"}]},
            headers={"Authorization": f"Bearer {key}", "X-Hermes-Session-Id": "python-session-id"})
        continued_result = [continued.status, await continued.json(),
                            continued.headers.get("X-Hermes-Session-Id")]
        streamed = await client.post("/v1/chat/completions",
            json={"model": "streamed-client-label", "stream": True,
                  "messages": [{"role": "user", "content": "Stream me"}]},
            headers={"Authorization": f"Bearer {key}", "X-Hermes-Session-Id": "python-session-id"})
        stream_text = await streamed.text()
        stream_data = [line[6:] for line in stream_text.splitlines() if line.startswith("data: ")]
        streamed_result = [streamed.status, stream_data,
                           streamed.headers.get("X-Hermes-Session-Id")]
    history = APIServerAdapter._build_response_conversation_history(
        [], prompt, {"final_response": "Hello from provider"}, "Hello from provider")
    stream_history = APIServerAdapter._build_response_conversation_history(
        [], "Stream me", {"final_response": "Stream answer"}, "Stream answer")
    print(json.dumps({"unauthorized": denied, "authorized": result,
                      "continued": continued_result, "streamed": streamed_result,
                      "history": history, "stream_history": stream_history}))

asyncio.run(main())
"""

MULTI_REFERENCE = r"""
import asyncio
import json
import sys
from types import MethodType, SimpleNamespace
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from gateway.config import PlatformConfig
from gateway.platforms.api_server import APIServerAdapter
import gateway.platforms.api_server_runs as runs

key, stored, cases = json.loads(sys.argv[1])
adapter = APIServerAdapter(PlatformConfig(enabled=True, extra={"key": key}))
calls = []

async def implicit(self, request, session_id):
    return session_id, None

def select_route(self, body, **kwargs):
    return None, {}, None

async def run_agent(self, **kwargs):
    calls.append({name: kwargs.get(name) for name in
                  ("user_message", "conversation_history", "ephemeral_system_prompt", "session_id")})
    return ({"final_response": "ok", "completed": True, "session_id": kwargs["session_id"]},
            {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2})

async def run_idempotent(self, request, body, compute, **kwargs):
    return await compute(), None

async def ensure_store(self):
    return object()

class Row:
    def __init__(self, message):
        self.message = message
    def as_openai_message(self):
        return self.message

class Messages:
    async def read_conversation(self, session_id):
        return [Row(message) for message in stored]

async def live_session(adapter, session_id):
    return session_id

runs._resolve_live_session_id = live_session
adapter._store_beside = lambda store: SimpleNamespace(aio=SimpleNamespace(messages=Messages()))
for name, function in [("_implicit_chat_session", implicit), ("_select_request_route", select_route),
                       ("_run_agent", run_agent), ("_run_idempotent", run_idempotent),
                       ("_ensure_store_async", ensure_store)]:
    setattr(adapter, name, MethodType(function, adapter))
app = web.Application()
app.router.add_post("/v1/chat/completions", adapter._handle_chat_completions)

async def main():
    results = []
    async with TestClient(TestServer(app)) as client:
        for name, body, extra in cases:
            calls.clear()
            headers = {"Authorization": f"Bearer {key}", **extra}
            if isinstance(body, str):
                response = await client.post("/v1/chat/completions", data=body,
                                             headers={**headers, "Content-Type": "application/json"})
            else:
                response = await client.post("/v1/chat/completions", json=body, headers=headers)
            payload = await response.json()
            results.append([name, response.status, payload if response.status != 200 else None,
                            list(calls)])
    print(json.dumps(results))

asyncio.run(main())
"""


def multi_cases():
    """(name, body, headers). Success cases must reach the agent; the rest must be rejected."""
    def user(text):
        return {"role": "user", "content": text}

    def part(kind, **fields):
        return {"type": kind, **fields}

    return [
        ["system, developer, history and current turn", {"messages": [
            {"role": "system", "content": "Rule A"}, {"role": "developer", "content": "ignored"},
            user("first"), {"role": "assistant", "content": "earlier"},
            {"role": "system", "content": "Rule B"}, user("second")]}, {}],
        ["history is replaced by the stored session", {"messages": [
            {"role": "system", "content": "Rule C"}, user("client copy"),
            {"role": "assistant", "content": "client reply"}, user("third")]},
         {"X-Hermes-Session-Id": "SESSION"}],
        ["last assistant message is the current turn", {"messages": [
            user("q"), {"role": "assistant", "content": "tail"}]}, {}],
        ["tool messages are ignored", {"messages": [user("q"), {"role": "tool", "content": "x"}]}, {}],
        ["text parts flatten", {"messages": [{"role": "user", "content": [
            part("text", text="a"), part(" INPUT_text ", text="b"), "c", 5,
            part("text", text=0), part("text", text="")]}]}, {}],
        ["system parts flatten", {"messages": [
            {"role": "system", "content": [part("text", text="s"), part("text", text=0), ["n"]]},
            user("u")]}, {}],
        ["empty system message keeps its separator", {"messages": [
            {"role": "system", "content": "A"}, {"role": "system", "content": ""}, user("u")]}, {}],
        ["null assistant content stays in history", {"messages": [
            user("q"), {"role": "assistant", "content": None, "tool_calls": [{"id": "1"}]},
            user("u")]}, {}],
        ["scalar content is stringified", {"messages": [user(42)]}, {}],
        ["numeric stream flag", {"stream": 0, "messages": [user("u")]}, {}],
        ["missing messages", {}, {}],
        ["empty messages", {"messages": []}, {}],
        ["string messages", {"messages": "hi"}, {}],
        ["system only", {"messages": [{"role": "system", "content": "s"}]}, {}],
        ["blank user", {"messages": [user("  ")]}, {}],
        ["null content", {"messages": [user(None)]}, {}],
        ["missing content", {"messages": [{"role": "user"}]}, {}],
        ["role case matters", {"messages": [{"role": "User", "content": "x"}]}, {}],
        ["file part in history", {"messages": [
            {"role": "assistant", "content": [part("file")]}, user("u")]}, {}],
        ["unknown part type", {"messages": [{"role": "user", "content": [part("audio")]}]}, {}],
        ["missing part type", {"messages": [{"role": "user", "content": [{"text": "x"}]}]}, {}],
        ["bad image scheme", {"messages": [{"role": "user", "content": [
            part("image_url", image_url={"url": "ftp://x"})]}]}, {}],
        ["empty image url", {"messages": [{"role": "user", "content": [
            part("input_image", image_url="")]}]}, {}],
        ["non-image data url", {"messages": [{"role": "user", "content": [
            part("image_url", image_url={"url": "data:text/plain,x"})]}]}, {}],
        ["bad image detail", {"messages": [{"role": "user", "content": [
            part("image_url", image_url={"url": "http://x/y.png", "detail": " "})]}]}, {}],
        ["invalid JSON", "{", {}],
    ]


class ProviderHandler(BaseHTTPRequestHandler):
    requests = []

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        self.requests.append({"path": self.path, "body": body, "authorization": self.headers.get("Authorization")})
        if body.get("stream"):
            frames = [
                {"choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {"content": "Stream "}, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {"content": "answer"}, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                {"choices": [], "usage": {"prompt_tokens": 15, "completion_tokens": 5,
                                             "total_tokens": 20,
                                             "prompt_tokens_details": {"cached_tokens": 3}}},
            ]
            payload = ("".join(f"data: {json.dumps(frame)}\n\n" for frame in frames)
                       + "data: [DONE]\n\n").encode()
            content_type = "text/event-stream"
        else:
            payload = json.dumps({"choices": [{"message": {"role": "assistant", "content": ANSWER},
                                              "finish_reason": "stop"}],
                                  "usage": {"prompt_tokens": 15, "completion_tokens": 5,
                                            "total_tokens": 20,
                                            "prompt_tokens_details": {"cached_tokens": 3}}}).encode()
            content_type = "application/json"
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


class NativeProviderHandler(BaseHTTPRequestHandler):
    requests = []

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        self.requests.append({"path": self.path, "body": body, "headers": {k.lower(): v for k, v in self.headers.items()}})
        if self.path.endswith("/messages"):
            frames = [
                {"type": "message_start", "message": {"role": "assistant", "usage": {
                    "input_tokens": 12, "cache_read_input_tokens": 3}}},
                {"type": "content_block_start", "index": 0, "content_block": {
                    "type": "text", "text": ""}},
                {"type": "content_block_delta", "index": 0, "delta": {
                    "type": "text_delta", "text": "Stream "}},
                {"type": "content_block_delta", "index": 0, "delta": {
                    "type": "text_delta", "text": "answer"}},
                {"type": "content_block_stop", "index": 0},
                {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {
                    "output_tokens": 5}},
                {"type": "message_stop"},
            ]
        elif self.path.endswith("/responses"):
            frames = [
                {"type": "response.output_text.delta", "delta": "Stream "},
                {"type": "response.output_text.delta", "delta": "answer"},
                {"type": "response.completed", "response": {"status": "completed",
                    "output": [{"type": "message", "role": "assistant", "content": [
                        {"type": "output_text", "text": "Stream answer"}]}],
                    "usage": {"input_tokens": 15, "output_tokens": 5,
                              "input_tokens_details": {"cached_tokens": 3}}}},
            ]
        else:
            self.send_error(404)
            return
        payload = "".join(f"data: {json.dumps(frame)}\n\n" for frame in frames).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


def request(base, token=None, *, session_id=None, prompt=PROMPT, model=MODEL,
            streaming=False, system=None):
    body = {"model": model, "stream": streaming,
            "messages": [{"role": "user", "content": prompt}]}
    if system is not None:
        body["system"] = system
    payload = json.dumps(body).encode()
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if session_id:
        headers["X-Hermes-Session-Id"] = session_id
    req = Request(base + "/v1/chat/completions", data=payload, headers=headers)
    try:
        response = urlopen(req, timeout=10)
    except HTTPError as error:
        response = error
    with response:
        body = response.read().decode()
        if streaming:
            result = [line[6:] for line in body.splitlines() if line.startswith("data: ")]
        else:
            result = json.loads(body)
        return response.status, result, response.headers.get("X-Hermes-Session-Id")


def normalize(result):
    status, body = result[:2]
    if status != 200:
        return status, body
    choice = body["choices"][0]
    return status, {
        "object": body["object"], "model": body["model"],
        "choice": {"index": choice["index"], "message": choice["message"],
                   "finish_reason": choice["finish_reason"]},
        "usage": body["usage"],
    }


def normalize_stream(result):
    status, frames, _session_id = result
    normalized = []
    for frame in frames:
        if frame == "[DONE]":
            normalized.append(frame)
        else:
            value = json.loads(frame)
            value.pop("id", None)
            value.pop("created", None)
            normalized.append(value)
    return status, normalized


def rust_gateway(binary, root, provider):
    state = root / "rust"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n"
        + NO_TOOLS,
        encoding="utf-8",
    )
    (profile / "SOUL.md").write_text(SOUL, encoding="utf-8")
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
    )
    try:
        line = process.stdout.readline()
        if not line:
            raise AssertionError(f"Rust gateway failed to bind: {process.stderr.read()}")
        base = line.strip().removeprefix("Gateway API listening at ")
        denied = request(base)
        result = request(base, KEY, system="attacker supplied system override")
        continued = request(base, KEY, session_id=result[2], prompt="Follow up")
        streamed = request(base, KEY, session_id=result[2], prompt=STREAM_PROMPT,
                           model=STREAM_MODEL, streaming=True,
                           system="attacker supplied system override")
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=5) != 0:
            raise AssertionError("Rust gateway did not shut down cleanly")
        return {"unauthorized": denied, "authorized": result,
                "continued": continued, "streamed": streamed, "state": state}
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def rust_native_stream(binary, root, provider, mode, credential_name, credential):
    state = root / f"rust-{mode}"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  api_mode: {mode}\n"
        f"  base_url: http://127.0.0.1:{provider.server_port}/v1/\n" + NO_TOOLS,
        encoding="utf-8",
    )
    (profile / "SOUL.md").write_bytes(b"\xff")
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               **{credential_name: credential})
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
    )
    try:
        line = process.stdout.readline()
        if not line:
            raise AssertionError(f"Rust {mode} gateway failed to bind: {process.stderr.read()}")
        base = line.strip().removeprefix("Gateway API listening at ")
        denied = request(base, prompt=STREAM_PROMPT, model=STREAM_MODEL, streaming=True)
        (profile / "SOUL.md").write_text(SOUL, encoding="utf-8")
        result = request(base, KEY, prompt=STREAM_PROMPT, model=STREAM_MODEL,
                         streaming=True, system="attacker supplied system override")
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=5) != 0:
            raise AssertionError(f"Rust {mode} gateway did not shut down cleanly")
        return {"unauthorized": denied, "streamed": result, "state": state}
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def compare(upstream, binary, root):
    provider = ThreadingHTTPServer(("127.0.0.1", 0), ProviderHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    try:
        env = reference_env(root)
        expected = json.loads(subprocess.check_output(
            [sys.executable, "-c", REFERENCE, json.dumps([KEY, PROFILE, MODEL, PROMPT])],
            cwd=upstream, env=env, text=True, timeout=30,
        ))
        expected_history = expected.pop("history")
        expected_stream_history = expected.pop("stream_history")
        expected = {name: (result[0], result[1]) if name not in {"continued", "streamed"} else
                    (result[0], result[1], result[2]) for name, result in expected.items()}
        actual = rust_gateway(binary, root, provider)
        check_equal("unauthorized chat completion", actual["unauthorized"][:2], expected["unauthorized"])
        check_equal("compatible chat completion response", normalize(actual["authorized"][:2]),
                    normalize(expected["authorized"]))
        check_equal("buffered usage follows pinned normalized token payload",
                    actual["authorized"][1]["usage"],
                    {"prompt_tokens": 15, "completion_tokens": 5, "total_tokens": 20})
        check_equal("session header is returned and echoed on continuation",
                    (actual["authorized"][2] == actual["continued"][2],
                     expected["continued"][2] == "python-session-id"), (True, True))
        check_equal("continued chat completion response", normalize(actual["continued"][:2]),
                    normalize(expected["continued"]))
        check_equal("streamed text-only chunks match pinned handler",
                    normalize_stream(actual["streamed"]), normalize_stream(expected["streamed"]))
        check_equal("stream usage follows pinned normalized token payload",
                    json.loads(actual["streamed"][1][-2])["usage"],
                    {"prompt_tokens": 15, "completion_tokens": 5, "total_tokens": 20})
        check_equal("streaming session header is returned and echoed",
                    (actual["streamed"][2] == actual["authorized"][2],
                     expected["streamed"][2] == "python-session-id"), (True, True))
        calls = ProviderHandler.requests
        check_equal("provider receives three configured-model requests", len(calls), 3)
        check_equal("configured provider path", calls[0]["path"], "/v1/chat/completions")
        check_equal("configured provider auth", calls[0]["authorization"], "Bearer synthetic-provider-key")
        check_equal("first request uses profile persona and plain user text", calls[0]["body"], {
            "model": MODEL, "messages": [{"role": "system", "content": PROFILE_SYSTEM},
                                          {"role": "user", "content": PROMPT}], "stream": False,
        })
        check_equal("continued request replays durable history", calls[1]["body"]["messages"], [
            {"role": "system", "content": PROFILE_SYSTEM},
            {"role": "user", "content": PROMPT},
            {"role": "assistant", "content": ANSWER},
            {"role": "user", "content": "Follow up"},
        ])
        check_equal("streamed request sends configured model and stream flag",
                    (calls[2]["body"]["model"], calls[2]["body"]["stream"]),
                    (MODEL, True))
        check_equal("profile SOUL overrides request-level system fields",
                    calls[2]["body"]["messages"][0], {"role": "system", "content": PROFILE_SYSTEM})
        with sqlite3.connect(actual["state"] / "profiles" / PROFILE / "sessions.sqlite3") as connection:
            payloads = connection.execute(
                "SELECT payload FROM messages WHERE session_id = ? ORDER BY sequence",
                (actual["authorized"][2],),
            ).fetchall()
        history = [json.loads(payload) for (payload,) in payloads]
        check_equal("profile SOUL is absent from durable conversation history",
                    [message["role"] for message in history],
                    ["user", "assistant", "user", "assistant", "user", "assistant"])
        check_equal("fresh buffered request persists the pinned user and reply pair",
                    [(m["role"], m["content"]) for m in history[:2]],
                    [(m["role"], m["content"]) for m in expected_history])
    finally:
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)

    native_provider = ThreadingHTTPServer(("127.0.0.1", 0), NativeProviderHandler)
    native_thread = Thread(target=native_provider.serve_forever, daemon=True)
    native_thread.start()
    try:
        expected = expected["streamed"]
        for mode, credential_name, credential, path, auth_header in [
            ("anthropic_messages", "HERMES_ANTHROPIC_MESSAGES_API_KEY", "synthetic-anthropic-key",
             "/v1/messages", "x-api-key"),
            ("codex_responses", "HERMES_RESPONSES_API_KEY", "synthetic-responses-key",
             "/v1/responses", "authorization"),
        ]:
            NativeProviderHandler.requests.clear()
            actual = rust_native_stream(binary, root, native_provider, mode, credential_name, credential)
            check_equal(f"{mode} stream still requires gateway authentication",
                        actual["unauthorized"][0], 401)
            check_equal(f"{mode} provider stream matches pinned chat writer",
                        normalize_stream(actual["streamed"]), normalize_stream(expected))
            check_equal(f"{mode} stream returns its durable session ID",
                        bool(actual["streamed"][2]), True)
            call = NativeProviderHandler.requests[0]
            check_equal(f"{mode} provider endpoint and credential",
                        (call["path"], call["headers"].get(auth_header)),
                        (path, credential if auth_header == "x-api-key" else f"Bearer {credential}"))
            check_equal(f"{mode} provider request is streaming and tool free",
                        (call["body"].get("stream"), "tools" not in call["body"]), (True, True))
            persona_field = "system" if mode == "anthropic_messages" else "instructions"
            check_equal(f"{mode} request uses profile SOUL instead of request override",
                        call["body"].get(persona_field), PROFILE_SYSTEM)
            check_equal(f"{mode} unauthenticated request never reaches provider",
                        len(NativeProviderHandler.requests), 1)
            state = actual["state"]
            session_id = actual["streamed"][2]
            database = state / "profiles" / PROFILE / "sessions.sqlite3"
            with sqlite3.connect(database) as connection:
                payloads = connection.execute(
                    "SELECT payload FROM messages WHERE session_id = ? ORDER BY sequence",
                    (session_id,),
                ).fetchall()
            history = [json.loads(payload) for (payload,) in payloads]
            check_equal(f"{mode} profile SOUL is absent from durable conversation history",
                        [message["role"] for message in history], ["user", "assistant"])
            check_equal(f"{mode} fresh stream persists the pinned user and reply pair",
                        [(m["role"], m["content"]) for m in history],
                        [(m["role"], m["content"]) for m in expected_stream_history])
            with sqlite3.connect(database) as connection:
                check_equal(f"{mode} fresh stream persists exactly one session",
                            connection.execute(
                                "SELECT COUNT(DISTINCT session_id), COUNT(*) FROM messages"
                            ).fetchone(), (1, 2))
    finally:
        native_provider.shutdown()
        native_provider.server_close()
        native_thread.join(timeout=2)


class MultiProviderHandler(ProviderHandler):
    requests = []


def post_raw(base, body, session_id=None):
    payload = body.encode() if isinstance(body, str) else json.dumps(body).encode()
    headers = {"Content-Type": "application/json", "Authorization": f"Bearer {KEY}"}
    if session_id:
        headers["X-Hermes-Session-Id"] = session_id
    try:
        response = urlopen(Request(base + "/v1/chat/completions", data=payload, headers=headers),
                           timeout=10)
    except HTTPError as error:
        response = error
    with response:
        return response.status, json.loads(response.read()), response.headers.get("X-Hermes-Session-Id")


def rust_multi_message(binary, root, provider, cases):
    state = root / "rust-multi"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n"
        + NO_TOOLS,
        encoding="utf-8",
    )
    (profile / "SOUL.md").write_text(SOUL, encoding="utf-8")
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
    )
    try:
        line = process.stdout.readline()
        if not line:
            raise AssertionError(f"Rust gateway failed to bind: {process.stderr.read()}")
        base = line.strip().removeprefix("Gateway API listening at ")
        seed = post_raw(base, {"messages": [{"role": "user", "content": PROMPT}]})
        results = []
        for name, body, headers in cases:
            session = seed[2] if headers else None
            before = len(MultiProviderHandler.requests)
            status, payload, derived = post_raw(base, body, session)
            sent = None
            if status == 200:
                messages = MultiProviderHandler.requests[before]["body"]["messages"]
                prompt = messages[0]["content"] if messages[0]["role"] == "system" else None
                extra = None
                if prompt is not None and prompt != PROFILE_SYSTEM:
                    if not prompt.startswith(PROFILE_SYSTEM + "\n\n"):
                        raise AssertionError(f"unexpected stored system prompt: {prompt!r}")
                    extra = prompt[len(PROFILE_SYSTEM) + 2:]
                rest = messages[1:] if prompt is not None else messages
                sent = {"user_message": rest[-1]["content"], "conversation_history": rest[:-1],
                        "ephemeral_system_prompt": extra}
            if sent is not None:
                sent["session_id"] = derived
            results.append([name, status, payload if status != 200 else None, sent])
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=5) != 0:
            raise AssertionError("Rust gateway did not shut down cleanly")
        return results, state
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def compare_multi_message(upstream, binary, root):
    cases = multi_cases()
    header_cases = {name for name, _, headers in cases if headers}
    stored = [{"role": "user", "content": PROMPT}, {"role": "assistant", "content": ANSWER}]
    expected = json.loads(subprocess.check_output(
        [sys.executable, "-c", MULTI_REFERENCE, json.dumps([KEY, stored, cases])],
        cwd=upstream, env=reference_env(root), text=True, timeout=60,
    ))
    provider = ThreadingHTTPServer(("127.0.0.1", 0), MultiProviderHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    try:
        actual, state = rust_multi_message(binary, root, provider, cases)
    finally:
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)
    check_equal("multi-message case count", len(actual), len(expected))
    for want, got in zip(expected, actual):
        name, status, error, calls = want
        check_equal(f"multi-message {name}: status", got[1], status)
        if status != 200:
            check_equal(f"multi-message {name}: error body", got[2], error)
            continue
        (call,) = calls
        derived = got[3].pop("session_id")
        check_equal(f"multi-message {name}: agent inputs", got[3], {
            "user_message": call["user_message"],
            "conversation_history": call["conversation_history"],
            # The agent strips the layered prompt (agent/turn_context.py), trimming the tail.
            "ephemeral_system_prompt": (call["ephemeral_system_prompt"] or "").strip() or None,
        })
        # A header-less request derives `api-<sha256[:16]>` of the system prompt, a newline
        # and the first user message, and the response header reports it.
        if name not in header_cases:
            check_equal(f"multi-message {name}: derived session ID", derived, call["session_id"])
    # Upstream flushes only rows outside conversation_history, so client supplied history is sent
    # to the model but never stored; Rust stores just the current user and assistant messages.
    with sqlite3.connect(state / "profiles" / PROFILE / "sessions.sqlite3") as connection:
        rows = connection.execute(
            "SELECT json_extract(payload, '$.role'), json_extract(payload, '$.content') "
            "FROM messages ORDER BY sequence").fetchall()
    stored_text = {content for _, content in rows}
    check_equal("client history is never stored",
                stored_text & {"client copy", "client reply", "earlier", "first"}, set())
    check_equal("current user messages are stored", {"second", "third", "tail"} <= stored_text, True)


DERIVE_REFERENCE = r"""
import json
import sys
from gateway.platforms.api_server import _derive_chat_session_id
print(json.dumps([_derive_chat_session_id(system, user) for system, user in json.loads(sys.argv[1])]))
"""

DERIVE_CASES = [
    [None, "Hello"], ["Rule A", "Hello"], ["Rule A\nRule B", "x"], ["", "Hello"],
    [None, "h\u00e9llo \U0001f600"], ["a\nb", "c"], [None, "with\nnewline"],
]


def compare_derived_ids(upstream, binary, root):
    """Drive the Rust gateway with each system prompt and opening message."""
    expected = json.loads(subprocess.check_output(
        [sys.executable, "-c", DERIVE_REFERENCE, json.dumps(DERIVE_CASES)],
        cwd=upstream, env=reference_env(root), text=True, timeout=60,
    ))
    provider = ThreadingHTTPServer(("127.0.0.1", 0), MultiProviderHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    state = root / "rust-derive"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n"
        + NO_TOOLS,
        encoding="utf-8",
    )
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
    )
    try:
        base = process.stdout.readline().strip().removeprefix("Gateway API listening at ")
        for (system, user), want in zip(DERIVE_CASES, expected):
            messages = ([{"role": "system", "content": system}] if system is not None else [])
            messages.append({"role": "user", "content": user})
            _, _, got = post_raw(base, {"messages": messages})
            check_equal(f"derived session ID for {[system, user]!r}", got, want)
    finally:
        process.kill()
        process.wait()
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)


IDEM_REFERENCE = r"""
import asyncio
import json
import sys
from types import MethodType
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from gateway.config import PlatformConfig
from gateway.platforms.api_server import APIServerAdapter

key, scenarios = json.loads(sys.argv[1])
adapter = APIServerAdapter(PlatformConfig(enabled=True, extra={"key": key}))
adapter._model_name = "profile-model"
calls = []

async def implicit(self, request, session_id):
    return session_id, None

def select_route(self, body, **kwargs):
    return None, {}, None

async def no_session_store(self):
    return None

async def run_agent(self, **kwargs):
    number = len(calls)
    calls.append(number)
    await asyncio.sleep(0.4)
    return ({"final_response": f"Answer {number}", "completed": True,
             "session_id": kwargs["session_id"]},
            {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2})

adapter._implicit_chat_session = MethodType(implicit, adapter)
adapter._select_request_route = MethodType(select_route, adapter)
adapter._ensure_store_async = MethodType(no_session_store, adapter)
adapter._run_agent = MethodType(run_agent, adapter)
app = web.Application()
app.router.add_post("/v1/chat/completions", adapter._handle_chat_completions)

async def main():
    out = []
    async with TestClient(TestServer(app)) as client:
        async def send(item):
            response = await client.post("/v1/chat/completions",
                json={"messages": [{"role": "user", "content": item["prompt"]}]},
                headers={"Authorization": f"Bearer {key}", **item["headers"]})
            payload = await response.json()
            shown = (payload["choices"][0]["message"]["content"]
                     if response.status == 200 else payload)
            return [response.status, shown, response.headers.get("X-Hermes-Session-Key"),
                    response.headers.get("X-Hermes-Session-Id")]
        for scenario in scenarios:
            before = len(calls)
            if scenario["concurrent"]:
                results = await asyncio.gather(*(send(i) for i in scenario["requests"]))
            else:
                results = [await send(i) for i in scenario["requests"]]
            out.append([scenario["name"], list(results), len(calls) - before])
    print(json.dumps(out))

asyncio.run(main())
"""


def idem_scenarios():
    keyed = {"Idempotency-Key": "retry-1"}
    same = [{"prompt": "Hello", "headers": keyed}] * 2
    return [
        {"name": "replay", "concurrent": False, "requests": same},
        {"name": "other body under the same key", "concurrent": False, "requests": [
            {"prompt": "Other", "headers": keyed}, {"prompt": "Other", "headers": keyed},
            {"prompt": "Hello", "headers": keyed}]},
        {"name": "no key and empty key", "concurrent": False, "requests": [
            {"prompt": "Hello", "headers": {}}, {"prompt": "Hello", "headers": {}},
            {"prompt": "Hello", "headers": {"Idempotency-Key": ""}}]},
        {"name": "distinct keys", "concurrent": False, "requests": [
            {"prompt": "Hello", "headers": {"Idempotency-Key": "a"}},
            {"prompt": "Hello", "headers": {"Idempotency-Key": "b"}}]},
        {"name": "concurrent duplicates", "concurrent": True, "requests": [
            {"prompt": "Hello", "headers": {"Idempotency-Key": "burst"}}] * 4},
        {"name": "session key", "concurrent": False, "requests": [
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "  channel-7 "}},
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "   "}},
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "k" * 256}},
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "k" * 257}},
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "café"}},
            {"prompt": "Hello", "headers": {"X-Hermes-Session-Key": "k" * 257,
                                             "X-Hermes-Session-Id": "api-0000000000000000"}}]},
    ]


class CountingHandler(BaseHTTPRequestHandler):
    count = 0

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        cls = type(self)
        number = cls.count
        cls.count += 1
        payload = json.dumps({"choices": [{"message": {
            "role": "assistant", "content": f"Answer {number}"}, "finish_reason": "stop"}]}).encode()
        import time
        time.sleep(0.4)
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


def compare_idempotency(upstream, binary, root):
    """Replay, conflict, concurrency and session-key behavior against the pinned adapter."""
    scenarios = idem_scenarios()
    expected = json.loads(subprocess.check_output(
        [sys.executable, "-c", IDEM_REFERENCE, json.dumps([KEY, scenarios])],
        cwd=upstream, env=reference_env(root), text=True, timeout=120,
    ))
    CountingHandler.count = 0
    provider = ThreadingHTTPServer(("127.0.0.1", 0), CountingHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    state = root / "rust-idem"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n"
        + NO_TOOLS,
        encoding="utf-8",
    )
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
    )

    def send(base, item):
        headers = {"Content-Type": "application/json", "Authorization": f"Bearer {KEY}",
                   **{k: v.encode("utf-8").decode("latin-1") for k, v in item["headers"].items()}}
        payload = json.dumps({"messages": [{"role": "user", "content": item["prompt"]}]}).encode()
        try:
            response = urlopen(Request(base + "/v1/chat/completions", data=payload,
                                       headers=headers), timeout=30)
        except HTTPError as error:
            response = error
        with response:
            body = json.loads(response.read())
            shown = (body["choices"][0]["message"]["content"]
                     if response.status == 200 else body)
            key = response.headers.get("X-Hermes-Session-Key")
            if key is not None:
                key = key.encode("latin-1").decode("utf-8")
            return [response.status, shown, key, response.headers.get("X-Hermes-Session-Id")]

    try:
        base = process.stdout.readline().strip().removeprefix("Gateway API listening at ")
        for want, scenario in zip(expected, scenarios):
            before = CountingHandler.count
            if scenario["concurrent"]:
                results = [None] * len(scenario["requests"])

                def run(index, item):
                    results[index] = send(base, item)
                threads = [Thread(target=run, args=(i, item))
                           for i, item in enumerate(scenario["requests"])]
                for t in threads:
                    t.start()
                for t in threads:
                    t.join()
            else:
                results = [send(base, item) for item in scenario["requests"]]
            name = want[0]
            check_equal(f"idempotency {name}: responses", [list(r) for r in results], want[1])
            check_equal(f"idempotency {name}: model calls", CountingHandler.count - before, want[2])
    finally:
        process.kill()
        process.wait()
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)


TOOL_CALLS = [
    {"id": "call_1", "name": "read_file", "args": {"path": "dir/note.txt"}},
    {"id": "call_2", "name": "read_file", "args": {"path": "dir/note.txt", "offset": 2, "limit": 3}},
    {"id": "call_3", "name": "read_file", "args": {"path": "missing\\file.txt", "offset": 4}},
    {"id": "call_4", "name": "search_files", "args": {"pattern": "needle  now"}},
    {"id": "call_5", "name": "todo_list", "args": {}},
    {"id": "call_6", "name": "todo_list", "args": {"todos": [{"id": "a", "content": "x",
                                                                 "status": "pending"}]}},
    {"id": "call_7", "name": "todo_list", "args": {"todos": [], "merge": True}},
]
# Tools the gateway blocks without approval emit no Rust progress, so only the label is checked.
LABEL_ONLY_CALLS = [
    {"id": "call_8", "name": "write_file", "args": {"path": "n.txt", "content": "x"}},
    {"id": "call_9", "name": "patch", "args": {"path": "p.txt", "old_string": "a", "new_string": "b"}},
]

TOOLS_REFERENCE = r"""
import asyncio
import json
import sys
from types import MethodType
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from gateway.config import PlatformConfig
from gateway.platforms.api_server import APIServerAdapter
import tools.file_tools, tools.todo_tool  # register the tool emoji like a live gateway

key, calls = json.loads(sys.argv[1])
adapter = APIServerAdapter(PlatformConfig(enabled=True, extra={"key": key}))

async def implicit(self, request, session_id):
    return session_id, None

def select_route(self, body, **kwargs):
    return None, {}, None

async def no_session_store(self):
    return None

def synthetic_stream(self, stream_q, on_done=None, **kwargs):
    async def produce():
        start, done = kwargs["tool_start_callback"], kwargs["tool_complete_callback"]
        for call in calls:
            start(call["id"], call["name"], call["args"])
            done(call["id"], call["name"], call["args"], "{}")
        # A completion without a start and an underscore tool never reach the wire.
        done("orphan", "read_file", {}, "{}")
        start("hidden", "_internal", {"path": "x"})
        done("hidden", "_internal", {"path": "x"}, "{}")
        await asyncio.sleep(0.2)
        stream_q.put_nowait("Done")
        return ({"final_response": "Done", "completed": True, "session_id": kwargs["session_id"]},
                {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2})
    task = asyncio.create_task(produce())
    def finished(future):
        if on_done is not None:
            on_done(future)
        stream_q.put_nowait(None)
    task.add_done_callback(finished)
    return task, [None]

adapter._implicit_chat_session = MethodType(implicit, adapter)
adapter._select_request_route = MethodType(select_route, adapter)
adapter._ensure_store_async = MethodType(no_session_store, adapter)
adapter._spawn_stream_agent = MethodType(synthetic_stream, adapter)
app = web.Application()
app.router.add_post("/v1/chat/completions", adapter._handle_chat_completions)

async def main():
    async with TestClient(TestServer(app)) as client:
        response = await client.post("/v1/chat/completions",
            json={"stream": True, "messages": [{"role": "user", "content": "Use tools"}]},
            headers={"Authorization": f"Bearer {key}"})
        print(json.dumps(await response.text()))

asyncio.run(main())
"""


class ToolProviderHandler(BaseHTTPRequestHandler):
    requests = []

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        self.requests.append(body)
        if len(self.requests) == 1:
            frames = [{"choices": [{"index": 0, "finish_reason": None, "delta": {
                "tool_calls": [{"index": index, "id": call["id"], "type": "function",
                                "function": {"name": call["name"],
                                             "arguments": json.dumps(call["args"])}}]}}]}
                      for index, call in enumerate(TOOL_CALLS)]
            frames.append({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
        else:
            frames = [{"choices": [{"index": 0, "delta": {"content": "Done"}, "finish_reason": None}]},
                      {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}]
        payload = ("".join(f"data: {json.dumps(frame)}\n\n" for frame in frames)
                   + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


def progress_events(text):
    events = []
    for block in text.split("\n\n"):
        lines = block.splitlines()
        if lines[:1] == ["event: hermes.tool.progress"]:
            events.append(json.loads(lines[1].removeprefix("data: ")))
    return events


def content_and_finish(text):
    chunks = [json.loads(line[6:]) for line in text.splitlines()
              if line.startswith("data: ") and line != "data: [DONE]"]
    return [(c["choices"][0]["delta"].get("content"), c["choices"][0]["finish_reason"])
            for c in chunks if "choices" in c][-2:]


def compare_tool_progress(upstream, binary, root):
    """Stream a turn whose provider requests seven tool calls through the Rust gateway."""
    expected_text = json.loads(subprocess.check_output(
        [sys.executable, "-c", TOOLS_REFERENCE, json.dumps([KEY, TOOL_CALLS + LABEL_ONLY_CALLS])],
        cwd=upstream, env=reference_env(root), text=True, timeout=60,
    ))
    expected = progress_events(expected_text)
    check_equal("pinned stream carries start and completion events only for started tools",
                len(expected), 2 * (len(TOOL_CALLS) + len(LABEL_ONLY_CALLS)))
    check_equal("pinned write_file and patch labels are their paths",
                [event["label"] for event in expected if event["status"] == "running"][-2:],
                ["n.txt", "p.txt"])
    expected = [event for event in expected
                if event["toolCallId"] in {call["id"] for call in TOOL_CALLS}]

    ToolProviderHandler.requests.clear()
    provider = ThreadingHTTPServer(("127.0.0.1", 0), ToolProviderHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    state = root / "rust-tools"
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    workspace = root / "workspace"
    (workspace / "dir").mkdir(parents=True)
    (workspace / "dir" / "note.txt").write_text("one\ntwo\nneedle now\nfour\n", encoding="utf-8")
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n",
        encoding="utf-8",
    )
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env, cwd=workspace,
    )
    try:
        line = process.stdout.readline()
        if not line:
            raise AssertionError(f"Rust gateway failed to bind: {process.stderr.read()}")
        base = line.strip().removeprefix("Gateway API listening at ")
        payload = json.dumps({"stream": True,
                              "messages": [{"role": "user", "content": "Use tools"}]}).encode()
        with urlopen(Request(base + "/v1/chat/completions", data=payload, headers={
                "Content-Type": "application/json", "Authorization": f"Bearer {KEY}"}),
                timeout=20) as response:
            actual_text = response.read().decode()
        check_equal("tool progress events match the pinned stream",
                    progress_events(actual_text), expected)
        check_equal("stream ends with the final text and a stop chunk",
                    content_and_finish(actual_text), content_and_finish(expected_text))
        check_equal("the provider is called once per model round", len(ToolProviderHandler.requests), 2)
        results = [m for m in ToolProviderHandler.requests[1]["messages"] if m["role"] == "tool"]
        check_equal("tool results are replayed with their call IDs",
                    [m["tool_call_id"] for m in results], [c["id"] for c in TOOL_CALLS])
        check_equal("workspace file content reaches the model",
                    "needle now" in results[0]["content"], True)
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=5) != 0:
            raise AssertionError("Rust gateway did not shut down cleanly")
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)


APPROVAL_REFERENCE = r"""
import asyncio
import json
import sys
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from gateway.config import PlatformConfig
from gateway.platforms.api_server import APIServerAdapter
from approval import gate
from approval.gateway_wait import _ApprovalEntry

key, cases = json.loads(sys.argv[1])
adapter = APIServerAdapter(PlatformConfig(enabled=True, extra={"key": key}))
RUN = "chatcmpl-reference"

class Queue:
    def put_threadsafe(self, item):
        pass

async def setup(request):
    mode = request.match_info["mode"]
    gate._gateway_queues.pop(RUN, None)
    adapter._register_stream_approval(request, RUN, Queue(), "session-id")
    if mode == "pending":
        gate._gateway_queues.setdefault(RUN, []).append(
            _ApprovalEntry({"command": "c", "request_id": "req-1"}))
    elif mode == "ended":
        adapter._run_approval_sessions.pop(RUN, None)
    return web.Response(text="ok")

app = web.Application()
app.router.add_post("/setup/{mode}", setup)
app.router.add_post("/v1/runs/{run_id}/approval", adapter._handle_run_approval)

async def main():
    out = []
    async with TestClient(TestServer(app)) as client:
        for name, mode, run, auth, body in cases:
            await client.post(f"/setup/{mode}")
            headers = {"Authorization": f"Bearer {key}"} if auth else {}
            response = await client.post(f"/v1/runs/{run or RUN}/approval", data=body, headers=headers)
            out.append([name, response.status, await response.json()])
    print(json.dumps(out))

asyncio.run(main())
"""


def approval_cases():
    """(name, upstream state, run or None, authenticated, raw body); `REQ` is the pending request."""
    def body(**fields):
        return json.dumps(fields)

    return [
        ("missing key", "pending", None, False, body(choice="once", request_id="REQ")),
        ("unknown run", "pending", "chatcmpl-unknown", True, body(choice="once")),
        ("invalid JSON", "pending", None, True, "{"),
        ("empty body object", "pending", None, True, body()),
        ("unknown choice", "pending", None, True, body(choice="maybe")),
        ("non-string choice", "pending", None, True, body(choice=["once"])),
        ("blank request id", "pending", None, True, body(choice="once", request_id="  ")),
        ("long request id", "pending", None, True, body(choice="once", request_id="x" * 257)),
        ("numeric request id", "pending", None, True, body(choice="once", request_id=7)),
        ("other request id", "pending", None, True, body(choice="once", request_id="other")),
        ("approve alias", "pending", None, True, body(choice=" Approve ", request_id="REQ")),
        ("run already ended", "ended", None, True, body(choice="once", request_id="REQ")),
    ]


class ApprovalProviderHandler(BaseHTTPRequestHandler):
    calls = 0

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        self.rfile.read(length)
        type(self).calls += 1
        if type(self).calls == 1:
            frames = [
                {"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function", "function": {
                        "name": "write_file",
                        "arguments": json.dumps({"path": "out.txt", "content": "x"})}}]},
                    "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
        else:
            frames = [
                {"choices": [{"index": 0, "delta": {"content": "Done"}, "finish_reason": None}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]
        payload = "".join(f"data: {json.dumps(frame)}\n\n" for frame in frames) + "data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(payload.encode())

    def log_message(self, *_args):
        pass


def post_approval(base, run_id, body, authenticated):
    headers = {"Content-Type": "application/json"}
    if authenticated:
        headers["Authorization"] = f"Bearer {KEY}"
    request_ = Request(f"{base}/v1/runs/{run_id}/approval", data=body.encode(), headers=headers)
    try:
        response = urlopen(request_, timeout=10)
    except HTTPError as error:
        response = error
    with response:
        return response.status, json.loads(response.read())


def rust_approval(binary, root, provider, cases):
    state = root / "rust-approval"
    workspace = root / "rust-approval-workspace"
    workspace.mkdir()
    profile = state / "profiles" / PROFILE
    profile.mkdir(parents=True)
    (profile / "config.yaml").write_text(
        f"model:\n  default: {MODEL}\n  base_url: http://127.0.0.1:{provider.server_port}/v1/\n",
        encoding="utf-8",
    )
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "WINDIR") if key in os.environ}
    env.update(API_SERVER_HOST="127.0.0.1", API_SERVER_PORT="0", API_SERVER_KEY=KEY,
               HERMES_CHAT_COMPLETIONS_API_KEY="synthetic-provider-key")
    process = subprocess.Popen(
        [str(binary), "--state-dir", str(state), "--profile", PROFILE, "gateway"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env, cwd=workspace,
    )
    try:
        line = process.stdout.readline()
        if not line:
            raise AssertionError(f"Rust gateway failed to bind: {process.stderr.read()}")
        base = line.strip().removeprefix("Gateway API listening at ")
        payload = json.dumps({"stream": True, "messages": [
            {"role": "user", "content": "Write it"}]}).encode()
        stream = urlopen(Request(base + "/v1/chat/completions", data=payload, headers={
            "Content-Type": "application/json", "Authorization": f"Bearer {KEY}"}), timeout=15)
        event = None
        for raw in stream:
            if raw.decode().startswith("event: approval.request"):
                event = json.loads(stream.readline().decode()[len("data: "):])
                break
        if event is None:
            raise AssertionError("Rust stream ended without an approval.request event")
        results = []
        for name, state_name, run, authenticated, body in cases:
            if state_name == "ended":
                continue
            status, answer = post_approval(
                base, run or event["run_id"], body.replace("REQ", event["request_id"]),
                authenticated)
            results.append([name, status, answer])
        stream.read()
        stream.close()
        results.append(["run already ended", *post_approval(
            base, event["run_id"], json.dumps({"choice": "once"}), True)])
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=5) != 0:
            raise AssertionError("Rust gateway did not shut down cleanly")
        return results, event
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def normalize_approval(result, run_id, request_id):
    name, status, body = result
    text = json.dumps(body).replace(run_id, "RUN").replace(request_id, "REQ")
    return [name, status, json.loads(text)]


def compare_approval_answers(upstream, binary, root):
    cases = approval_cases()
    expected = json.loads(subprocess.check_output(
        [sys.executable, "-c", APPROVAL_REFERENCE, json.dumps([KEY, [
            [name, state, run, auth, body.replace("REQ", "req-1")]
            for name, state, run, auth, body in cases]])],
        cwd=upstream, env=reference_env(root), text=True, timeout=60,
    ))
    ApprovalProviderHandler.calls = 0
    provider = ThreadingHTTPServer(("127.0.0.1", 0), ApprovalProviderHandler)
    thread = Thread(target=provider.serve_forever, daemon=True)
    thread.start()
    try:
        actual, event = rust_approval(binary, root, provider, cases)
    finally:
        provider.shutdown()
        provider.server_close()
        thread.join(timeout=2)
    check_equal("approval answer case names", [item[0] for item in actual],
                [item[0] for item in expected])
    wanted = {item[0]: item for item in expected}
    for item in actual:
        got = normalize_approval(item, event["run_id"], event["request_id"])
        want = normalize_approval(wanted[item[0]], "chatcmpl-reference", "req-1")
        check_equal(f"approval answer {item[0]}: status", got[1], want[1])
        if item[0] == "missing key":
            # Rust words its own authentication error, as in the other gateway routes.
            continue
        check_equal(f"approval answer {item[0]}: body", got[2], want[2])
    check_equal("approved write ran",
                (root / "rust-approval-workspace" / "out.txt").exists(), True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", subprocess.check_output(
        ["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True,
    ).strip(), UPSTREAM)
    with TemporaryDirectory(prefix="hermes-gateway-chat-") as directory:
        compare(upstream, binary, Path(directory))
        multi_root = Path(directory) / "multi"
        multi_root.mkdir()
        compare_multi_message(upstream, binary, multi_root)
        derive_root = Path(directory) / "derive"
        derive_root.mkdir()
        compare_derived_ids(upstream, binary, derive_root)
        tools_root = Path(directory) / "tools"
        tools_root.mkdir()
        compare_tool_progress(upstream, binary, tools_root)
        idem_root = Path(directory) / "idem"
        idem_root.mkdir()
        compare_idempotency(upstream, binary, idem_root)
        approval_root = Path(directory) / "approval"
        approval_root.mkdir()
        compare_approval_answers(upstream, binary, approval_root)
    print("Buffered and native provider SSE agree with the pinned Python chat writer.")


if __name__ == "__main__":
    main()
