"""Compare a scripted Rust turn and resume with the pinned Python AIAgent."""

import argparse
import json
import os
import re
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest.mock import MagicMock, patch

UPSTREAM = "403e21026342e4fb5856fee10926213e10b9e678"


def check_equal(label, actual, expected):
    if actual != expected:
        raise AssertionError(f"{label}: {actual!r} != {expected!r}")


def runtime_identity(model, platform, provider=None):
    """Upstream `_timestamp_line` runtime identity trailer for the ported prompt shape."""
    lines = [f"Model: {model}"]
    if provider:
        lines.append(f"Provider: {provider}")
    lines.append(f"Platform: {platform}")
    return "\n".join(lines)


def profile_system_prompt(persona, model, platform, provider=None):
    """Selected persona plus the persisted runtime identity trailer, joined like the prompt."""
    parts = [part for part in (persona, runtime_identity(model, platform, provider)) if part]
    return "\n\n".join(parts)


def project(messages):
    """Compare the ordered message roles, text, and tool identity."""
    result = []
    for message in messages:
        role = message["role"]
        if message.get("tool_calls"):
            check_equal("tool caller", role, "assistant")
            check_equal("tool-call assistant content", message.get("content") or "", "")
            result.append({
                "role": "assistant_tool_calls",
                "calls": [{
                    "id": call["id"],
                    "name": call["function"]["name"],
                    "arguments": json.loads(call["function"]["arguments"]),
                } for call in message["tool_calls"]],
            })
        else:
            item = {"role": role, "content": message.get("content")}
            if role == "tool":
                item["tool_call_id"] = message["tool_call_id"]
            result.append(item)
    return result


def run_python(upstream, home, call):
    sys.path.insert(0, str(upstream))
    home.mkdir()
    (home / "config.yaml").write_text(
        "updates:\n  check: false\n"
        "models_dev:\n  url: http://127.0.0.1:9/api.json\n"
        "skills:\n  creation_nudge_interval: 0\n"
        "memory:\n  nudge_interval: 0\n",
        encoding="utf-8",
    )
    isolated_env = {
        name: os.environ[name]
        for name in ("PATH", "LANG", "LC_ALL", "SYSTEMROOT")
        if name in os.environ
    }
    isolated_env.update(HERMES_HOME=str(home), HOME=str(home), USERPROFILE=str(home))
    with patch.dict(os.environ, isolated_env, clear=True):
        from persistence_assembly import open_persistence, profile_scope
        from run_agent import AIAgent
        from tests.agent.test_run_agent import _make_tool_defs, _mock_response, _mock_tool_call
        from tests.e2e.core.history._helpers import views

        session_id = "scripted-parity"
        scope = profile_scope(home=home)

        def turn(user, replies, history=None):
            db = open_persistence(scope)
            agent = AIAgent(
                api_key="fixture-key",
                base_url="http://127.0.0.1:9/v1",
                provider="custom",
                model="fixture-model",
                quiet_mode=True,
                skip_context_files=True,
                skip_memory=True,
                persistence=db,
                session_id=session_id,
            )
            try:
                agent.client = MagicMock()
                agent.client.chat.completions.create.side_effect = replies
                agent._cached_system_prompt = "You are helpful."
                agent._use_prompt_caching = False
                agent.compression_enabled = False
                agent.save_trajectories = False
                return agent.run_conversation(user, conversation_history=history)["final_response"]
            finally:
                agent.close()
                db.close()

        def echo(name, arguments, *_args, **_kwargs):
            check_equal("tool name", name, call["name"])
            return arguments["text"]

        with (
            patch("tools.schemas.get_tool_definitions", return_value=_make_tool_defs(call["name"])),
            patch("tools.schemas.check_toolset_requirements", return_value={}),
            patch("agent.process_bootstrap.OpenAI"),
            patch("hermes_cli.plugins.discover_plugins"),
            patch("tools.calls.handle_function_call", side_effect=echo) as tool,
        ):
            first = turn("echo hello", [
                _mock_response(content="", finish_reason="tool_calls", tool_calls=[
                    _mock_tool_call(call["name"], json.dumps(call["arguments"]), call["id"]),
                ]),
                _mock_response(content="Hello there."),
            ])
            check_equal("tool invocation count", tool.call_count, 1)
            first_history, _ = views(home, session_id)
            resumed = turn("continue", [_mock_response(content="Continued.")], first_history)
            final_history, _ = views(home, session_id)
        return first, project(first_history), resumed, project(final_history)


def run_rust(binary, home, call, reference):
    first, first_history, resumed, final_history = reference
    fixture = home.parent / "fixture.json"

    def run(*args):
        return subprocess.check_output(
            [str(binary), "--state-dir", str(home), *args], text=True, timeout=30,
        )

    fixture.write_text(json.dumps([
        {"reply": {"type": "tool_calls", "calls": [call]}},
        {"reply": {"type": "text", "chunks": ["Hello", " there."]}},
    ]), encoding="utf-8")
    events = [json.loads(line) for line in run(
        "chat", "-q", "echo hello", "--fixture", str(fixture), "--json",
    ).splitlines()]
    check_equal("first Rust response", events[-1]["response"], first)
    session_id = events[-1]["session_id"]
    from session_rules.session_ids import DEFAULT_HEX_LEN, is_known_session_id

    check_equal("recognized upstream ID", is_known_session_id(session_id), True)
    check_equal("interactive ID shape", bool(re.fullmatch(
        rf"\d{{8}}_\d{{6}}_[0-9a-f]{{{DEFAULT_HEX_LEN}}}", session_id,
    )), True)
    check_equal("first durable transcript", json.loads(run("transcript", session_id)), first_history)

    fixture.write_text(json.dumps([{
        "expected_messages": [*first_history, {"role": "user", "content": "continue"}],
        "reply": {"type": "text", "chunks": ["Continued."]},
    }]), encoding="utf-8")
    events = [json.loads(line) for line in run(
        "chat", "-q", "continue", "--resume", session_id, "--fixture", str(fixture), "--json",
    ).splitlines()]
    check_equal("resumed Rust response", events[-1]["response"], resumed)
    check_equal("resumed durable transcript", json.loads(run("transcript", session_id)), final_history)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    revision = subprocess.check_output(
        ["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True,
    ).strip()
    check_equal("upstream HEAD", revision, UPSTREAM)
    call = {"id": "c1", "name": "fixture_echo", "arguments": {"text": "hello"}}
    with TemporaryDirectory(prefix="hermes-parity-") as directory:
        root = Path(directory)
        reference = run_python(upstream, root / "python", call)
        run_rust(args.rust_binary.resolve(strict=True), root / "rust", call, reference)
    print("Responses and durable tool and text replay agree with pinned Python upstream.")


if __name__ == "__main__":
    main()
