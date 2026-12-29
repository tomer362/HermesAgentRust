"""Compare streamed Responses requests and normalization to pinned Python Hermes."""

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
EVENTS_TOOL = [
    {"type": "response.output_item.done", "output_index": 0, "item": {
        "type": "reasoning", "id": "rs_1", "encrypted_content": "blob-one",
        "summary": [{"type": "summary_text", "text": "plan"}]}},
    {"type": "response.output_item.added", "output_index": 1, "item": {
        "type": "message", "id": "msg_a", "role": "assistant", "phase": "final_answer", "content": []}},
    {"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_a", "delta": "I will check."},
    {"type": "response.output_item.done", "output_index": 1, "item": {
        "type": "message", "id": "msg_a", "role": "assistant", "status": "completed", "phase": "final_answer",
        "content": [{"type": "output_text", "text": "I will check."}]}},
    {"type": "response.output_item.added", "output_index": 2, "item": {
        "type": "function_call", "id": "fc_stream", "call_id": "call_stream", "name": "fixture_echo", "arguments": ""}},
    {"type": "response.function_call_arguments.delta", "output_index": 2, "item_id": "fc_stream",
     "delta": '{"text":"Echo result"}'},
    {"type": "response.output_item.done", "output_index": 2, "item": {
        "type": "function_call", "id": "fc_stream", "call_id": "call_stream", "name": "fixture_echo",
        "arguments": '{"text":"Echo result"}', "status": "completed"}},
    {"type": "response.completed", "response": {"status": "completed", "output": None}},
]
EVENTS_TEXT = [
    {"type": "response.output_item.done", "output_index": 0, "item": {
        "type": "reasoning", "id": "rs_2", "encrypted_content": "blob-two", "summary": []}},
    {"type": "response.output_text.delta", "delta": "Done."},
    {"type": "response.completed", "response": {"status": "completed", "output": None}},
]
REFERENCE = r'''
import json, sys
from types import SimpleNamespace
from agent.codex_runtime import _CodexResponseAssembler
from agent.transports.codex import ResponsesApiTransport
model, tool, events_tool, events_text, system_prompt, effort = json.loads(sys.argv[1])
from hermes_constants import resolve_reasoning_config
reasoning_config = resolve_reasoning_config({"agent": {"reasoning_effort": effort}} if effort is not None else {}, model)
t = ResponsesApiTransport()
tools = [tool]
messages = [{"role":"system", "content":system_prompt}, {"role":"user", "content":"Hi"}]
def request_for(messages):
    return t.build_kwargs(model, messages, tools, base_url="https://api.openai.com/v1", session_id="soul-parity",
                          reasoning_config=reasoning_config)
first_request = request_for(messages)
response_tools = t.convert_tools(tools)
def normalize(events):
    assembler = _CodexResponseAssembler(model=model, on_text_delta=lambda _text: None,
        on_reasoning_delta=None, on_commentary_message=None, on_first_delta=None)
    for event in events:
        assembler.feed(event)
    response = assembler.result()
    def ns(value):
        if isinstance(value, dict):
            return SimpleNamespace(**{key: ns(item) for key, item in value.items()})
        if isinstance(value, list):
            return [ns(item) for item in value]
        return value
    response.output = ns(response.output)
    return t.normalize_response(response)
first = normalize(events_tool)
assert first.finish_reason == "tool_calls"
messages.append({"role":"assistant", "content":first.content, "tool_calls":[
    {"id":call.id, "type":"function", "function":{"name":call.name, "arguments":call.arguments}}
    for call in first.tool_calls
], "codex_reasoning_items":first.provider_data["codex_reasoning_items"],
   "codex_message_items":first.provider_data.get("codex_message_items")})
messages.extend({"role":"tool", "tool_call_id":call.id, "content":"Echo result"} for call in first.tool_calls)
second_request = request_for(messages)
second = normalize(events_text)
messages.append({"role":"assistant", "content":second.content,
                 "codex_reasoning_items":second.provider_data["codex_reasoning_items"],
                 "codex_message_items":second.provider_data.get("codex_message_items")})
messages.append({"role":"user", "content":"Again"})
third_request = request_for(messages)
print(json.dumps({"inputs":[first_request["input"], second_request["input"], third_request["input"]],
                  "include":first_request["include"], "reasoning":first_request.get("reasoning"),
                  "instructions":[first_request["instructions"], second_request["instructions"], third_request["instructions"]],
                  "tools":response_tools, "answer":second.content}))
'''


def compare(upstream: Path, binary: Path, root: Path, with_soul: bool, effort=None):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            check_equal("Responses endpoint", self.path, "/v1/responses")
            request = json.loads(self.rfile.read(int(self.headers["content-length"])))
            requests.append(request)
            frames = EVENTS_TOOL if len(requests) == 1 else EVENTS_TEXT
            if len(requests) == 3:
                frames = EVENTS_TEXT[1:]
            payload = "".join(f"data: {json.dumps(frame)}\n\n" for frame in frames).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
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
                    "--model", MODEL, "--base-url", base, "--api-mode", "codex_responses", "--fixture-tools", "--stream", "--json"],
                    env=env, text=True, capture_output=True, check=True)
            session = json.loads(chat("Hi").stdout.splitlines()[-1])["session_id"]
            result = chat("Again", "--resume", session)
        finally:
            server.shutdown()
            thread.join()

    expected = json.loads(subprocess.check_output([sys.executable, "-c", REFERENCE,
        json.dumps([MODEL, TOOL, EVENTS_TOOL, EVENTS_TEXT,
                    profile_system_prompt(SOUL if with_soul else None, MODEL, "cli"),
                    {"false": False, "true": True, "null": None}.get(effort, effort)])], cwd=upstream, text=True))
    check_equal("stream request flag", [request["stream"] for request in requests], [True] * 3)
    check_equal("streamed Responses input replay", [request["input"] for request in requests], expected["inputs"])
    check_equal("streamed Responses instructions", [request["instructions"] for request in requests], expected["instructions"])
    check_equal("Responses include", [request["include"] for request in requests], [expected["include"]] * 3)
    check_equal("Responses reasoning field", [request.get("reasoning") for request in requests], [expected["reasoning"]] * 3)
    check_equal("Responses function schemas", requests[0]["tools"], expected["tools"])
    check_equal("committed response", json.loads(result.stdout.splitlines()[-1])["response"], expected["answer"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    parser.add_argument("--soul", action="store_true", help="include the selected profile's SOUL.md")
    parser.add_argument("--reasoning-effort", help="agent.reasoning_effort YAML scalar for the selected profile")
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", subprocess.check_output(["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True).strip(), UPSTREAM)
    with TemporaryDirectory(prefix="hermes-responses-stream-parity-") as directory:
        compare(upstream, binary, Path(directory).resolve(), args.soul, args.reasoning_effort)
    print("Streamed Responses text, reasoning replay across resume, function completion/replay, terminal handling, and schemas agree with pinned Python Hermes.")


if __name__ == "__main__":
    main()
