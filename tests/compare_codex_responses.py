"""Compare buffered Responses input, output normalization, and tool replay to pinned Hermes."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread

from compare_scripted_turn import UPSTREAM, check_equal, profile_system_prompt

MODEL = "test-responses-model"
TOOL = {"type": "function", "function": {
    "name": "fixture_echo", "description": "Return the supplied text unchanged.",
    "parameters": {"type": "object", "properties": {"text": {"type": "string"}},
                   "required": ["text"], "additionalProperties": False},
}}
SOUL = "Respond as a concise field researcher."

REFERENCE = r'''
import json, sys
from types import SimpleNamespace
from agent.transports.codex import ResponsesApiTransport
model, tool, system_prompt, effort = json.loads(sys.argv[1])
from hermes_constants import resolve_reasoning_config
reasoning_config = resolve_reasoning_config({"agent": {"reasoning_effort": effort}} if effort is not None else {}, model)
t = ResponsesApiTransport()
tools = [tool]
messages = [{"role": "system", "content": system_prompt}, {"role": "user", "content": "Hi"}]
def request_for(messages):
    return t.build_kwargs(model, messages, tools, base_url="https://api.openai.com/v1", session_id="soul-parity",
                          reasoning_config=reasoning_config)
first = request_for(messages)
first_tools = t.convert_tools(tools)
def reasoning(item_id, blob, summary):
    return SimpleNamespace(type="reasoning", id=item_id, status=None, encrypted_content=blob,
                           summary=[SimpleNamespace(type="summary_text", text=text) for text in summary])
response = SimpleNamespace(status="completed", output=[
    reasoning("rs_1", "blob-one", ["plan"]),
    SimpleNamespace(type="message", role="assistant", status="completed", phase=None,
                    content=[SimpleNamespace(type="output_text", text="Checking first.", refusal=None)]),
    SimpleNamespace(type="function_call", status="completed", id="fc_first", call_id="call_first",
                    name="fixture_echo", arguments='{"text":"Echo result"}'),
], output_text=None, error=None)
normalized = t.normalize_response(response)
assert normalized.finish_reason == "tool_calls"
messages.append({"role": "assistant", "content": normalized.content, "tool_calls": [
    {"id": call.id, "type": "function", "function": {"name": call.name, "arguments": call.arguments}}
    for call in normalized.tool_calls
], "codex_reasoning_items": normalized.provider_data["codex_reasoning_items"],
   "codex_message_items": normalized.provider_data.get("codex_message_items")})
messages.extend({"role": "tool", "tool_call_id": call.id, "content": "Echo result"}
               for call in normalized.tool_calls)
second = request_for(messages)
final = t.normalize_response(SimpleNamespace(status="completed", output=[
    reasoning("rs_2", "blob-two", []),
    SimpleNamespace(type="message", role="assistant", status="completed", phase=None,
                    content=[SimpleNamespace(type="output_text", text="Done.", refusal=None)])
], output_text=None, error=None))
messages.append({"role": "assistant", "content": final.content,
                 "codex_reasoning_items": final.provider_data["codex_reasoning_items"],
                 "codex_message_items": final.provider_data.get("codex_message_items")})
messages.append({"role": "user", "content": "Again"})
third = request_for(messages)
print(json.dumps({"inputs": [first["input"], second["input"], third["input"]], "include": first["include"], "reasoning": first.get("reasoning"),
                  "instructions": [first["instructions"], second["instructions"], third["instructions"]], "tools": first_tools,
                  "answer": final.content}))
'''


def compare(upstream: Path, binary: Path, root: Path, with_soul: bool, effort=None):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            check_equal("Responses endpoint", self.path, "/v1/responses")
            request = json.loads(self.rfile.read(int(self.headers["content-length"])))
            requests.append(request)
            if len(requests) == 1:
                response = {"status": "completed", "output": [
                    {"type": "reasoning", "id": "rs_1", "encrypted_content": "blob-one",
                     "summary": [{"type": "summary_text", "text": "plan"}]},
                    {"type": "message", "role": "assistant", "status": "completed", "content": [
                        {"type": "output_text", "text": "Checking first."}]},
                    {"type": "function_call", "status": "completed", "id": "fc_first",
                     "call_id": "call_first", "name": "fixture_echo", "arguments": '{"text":"Echo result"}'},
                ]}
            else:
                response = {"status": "completed", "output": [
                    {"type": "reasoning", "id": "rs_2", "encrypted_content": "blob-two", "summary": []},
                    {"type": "message", "role": "assistant",
                    "status": "completed", "content": [{"type": "output_text", "text": "Done."}]}]}
                if len(requests) == 3:
                    response["output"] = response["output"][1:]
            payload = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            base = f"http://127.0.0.1:{server.server_port}/v1"
            state = root / "rust"
            profile_selection = []
            config = "{}\n" if effort is None else f"agent:\n  reasoning_effort: {effort}\n"
            state.mkdir(parents=True, exist_ok=True)
            (state / "config.yaml").write_text(config, encoding="utf-8")
            if with_soul:
                profile = state / "profiles" / "persona"
                profile.mkdir(parents=True)
                (profile / "config.yaml").write_text(config, encoding="utf-8")
                (profile / "SOUL.md").write_text(SOUL + "\n", encoding="utf-8")
                (state / "SOUL.md").write_text("Wrong default persona must not leak.\n", encoding="utf-8")
                profile_selection = ["--profile", "persona"]
            env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
            env["OPENAI_API_KEY"] = "ambient-key-must-not-win"
            env["HERMES_RESPONSES_API_KEY"] = "test-only-key"
            def chat(query, *resume):
                return subprocess.run([str(binary), "--state-dir", str(state), "chat", "-q", query,
                    *resume, *profile_selection,
                    "--model", MODEL, "--base-url", base, "--api-mode", "codex_responses", "--fixture-tools", "--json"],
                    env=env, text=True, capture_output=True, check=True)
            first_turn = chat("Hi")
            session = json.loads(first_turn.stdout.splitlines()[-1])["session_id"]
            result = chat("Again", "--resume", session)
        finally:
            server.shutdown()
            thread.join()

    sys.path.insert(0, str(upstream))
    expected = json.loads(subprocess.check_output([sys.executable, "-c", REFERENCE,
        json.dumps([MODEL, TOOL, profile_system_prompt(SOUL if with_soul else None, MODEL, "cli"),
                    EFFORT_VALUES.get(effort, effort)])], cwd=upstream, text=True))
    check_equal("Responses input replay", [request["input"] for request in requests], expected["inputs"])
    check_equal("Responses instructions", [request["instructions"] for request in requests], expected["instructions"])
    check_equal("Responses include", [request["include"] for request in requests], [expected["include"]] * 3)
    check_equal("Responses reasoning field", [request.get("reasoning") for request in requests], [expected["reasoning"]] * 3)
    check_equal("Responses function schemas", requests[0]["tools"], expected["tools"])
    check_equal("committed response", json.loads(result.stdout.splitlines()[-1])["response"], expected["answer"])


EFFORT_VALUES = {"false": False, "true": True, "null": None}

ORDER_REFERENCE = r'''
import json, sys
from types import SimpleNamespace
from agent.transports.codex import ResponsesApiTransport
model, tool, scenario = json.loads(sys.argv[1])
t = ResponsesApiTransport()
tools = [tool]
def request_for(messages):
    return t.build_kwargs(model, messages, tools, base_url="https://api.openai.com/v1", session_id="order-parity")
def reasoning(item_id, blob):
    return SimpleNamespace(type="reasoning", id=item_id, status=None, encrypted_content=blob, summary=[])
messages = [{"role": "user", "content": "Hi"}]
inputs = [request_for(messages)["input"]]
if scenario == "order":
    response = SimpleNamespace(status="completed", output=[
        reasoning("rs_before", "blob-before"),
        SimpleNamespace(type="function_call", status="completed", id="fc_o", call_id="call_o",
                        name="fixture_echo", arguments='{"text":"Echo result"}'),
        reasoning("rs_after", "blob-after"),
    ], output_text=None, error=None)
    normalized = t.normalize_response(response)
    assert normalized.finish_reason == "tool_calls"
    messages.append({"role": "assistant", "content": normalized.content, "tool_calls": [
        {"id": call.id, "type": "function", "function": {"name": call.name, "arguments": call.arguments},
         "_codex_output_index": call._codex_output_index}
        for call in normalized.tool_calls
    ], "codex_reasoning_items": normalized.provider_data["codex_reasoning_items"],
       "codex_message_items": normalized.provider_data.get("codex_message_items")})
    messages.extend({"role": "tool", "tool_call_id": call.id, "content": "Echo result"}
                    for call in normalized.tool_calls)
    inputs.append(request_for(messages)["input"])
else:
    from agent.turn_empty_response import add_empty_response_retry_hint
    from session_rules.turns import _CODEX_INCOMPLETE_NUDGE
    only = t.normalize_response(SimpleNamespace(status="completed", output=[reasoning("rs_only", "blob-only")],
                                                output_text=None, error=None))
    assert only.finish_reason == "stop" and not only.content, (only.finish_reason, only.content)
    retry = [dict(messages[0])]
    agent = SimpleNamespace(_empty_response_retry_hint=_CODEX_INCOMPLETE_NUDGE)
    add_empty_response_retry_hint(agent, retry)
    inputs.extend([request_for(retry)["input"]] * 2)
print(json.dumps({"inputs": inputs}))
'''


def compare_scenario(upstream: Path, binary: Path, root: Path, scenario: str):
    """Reasoning after a call (replayed by output index) and reasoning-only turns (nudged retry)."""
    requests = []
    if scenario == "order":
        replies = [[
            {"type": "reasoning", "id": "rs_before", "encrypted_content": "blob-before", "summary": []},
            {"type": "function_call", "status": "completed", "id": "fc_o", "call_id": "call_o",
             "name": "fixture_echo", "arguments": '{"text":"Echo result"}'},
            {"type": "reasoning", "id": "rs_after", "encrypted_content": "blob-after", "summary": []},
        ], [{"type": "message", "role": "assistant", "status": "completed",
             "content": [{"type": "output_text", "text": "Done."}]}]]
    else:
        only = {"type": "reasoning", "id": "rs_only", "encrypted_content": "blob-only", "summary": []}
        replies = [[only], [only], [{"type": "message", "role": "assistant", "status": "completed",
                                     "content": [{"type": "output_text", "text": "Done."}]}]]

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            requests.append(json.loads(self.rfile.read(int(self.headers["content-length"]))))
            payload = json.dumps({"status": "completed", "output": replies[len(requests) - 1]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *_):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "WINDIR") if key in os.environ}
            env["HERMES_RESPONSES_API_KEY"] = "test-only-key"
            result = subprocess.run([str(binary), "--state-dir", str(root / "rust"), "chat", "-q", "Hi",
                "--model", MODEL, "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
                "--api-mode", "codex_responses", "--fixture-tools", "--json"],
                env=env, text=True, capture_output=True, check=True)
        finally:
            server.shutdown()
            thread.join()
    check_equal("committed response", json.loads(result.stdout.splitlines()[-1])["response"], "Done.")
    expected = json.loads(subprocess.check_output([sys.executable, "-c", ORDER_REFERENCE,
        json.dumps([MODEL, TOOL, scenario])], cwd=upstream, text=True))
    check_equal(f"Responses {scenario} input", [request["input"] for request in requests], expected["inputs"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    parser.add_argument("--soul", action="store_true", help="include the selected profile's SOUL.md")
    parser.add_argument("--reasoning-effort", help="agent.reasoning_effort YAML scalar for the selected profile")
    parser.add_argument("--scenario", choices=["order", "thinking-only"],
                        help="reasoning after a call replayed by output index, or a reasoning-only turn retry")
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", subprocess.check_output(["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True).strip(), UPSTREAM)
    with TemporaryDirectory(prefix="hermes-responses-parity-") as directory:
        if args.scenario:
            compare_scenario(upstream, binary, Path(directory).resolve(), args.scenario)
            print(f"Responses {args.scenario} reasoning scenario agrees with pinned Python Hermes.")
            return
        compare(upstream, binary, Path(directory).resolve(), args.soul, args.reasoning_effort)
    print("Buffered Responses text, preamble, reasoning replay across resume, function output replay, and schemas agree with pinned Python Hermes.")


if __name__ == "__main__":
    main()
