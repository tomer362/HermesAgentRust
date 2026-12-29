"""Compare Rust and the upstream agent against the same loopback provider."""

import argparse
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch
from contextlib import ExitStack

from compare_scripted_turn import UPSTREAM, check_equal, profile_system_prompt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    parser.add_argument("--stream", action="store_true")
    parser.add_argument("--fixture-tools", action="store_true")
    parser.add_argument("--soul", action="store_true", help="compare a profile-local SOUL.md persona")
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    check_equal("upstream HEAD", subprocess.check_output(
        ["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True,
    ).strip(), UPSTREAM)
    binary = args.rust_binary.resolve(strict=True)
    sys.path.insert(0, str(upstream))
    env = {name: os.environ[name] for name in ("PATH", "SYSTEMROOT") if name in os.environ}

    with TemporaryDirectory(prefix="hermes-provider-parity-") as directory:
        root = Path(directory)
        home = root / "python"
        home.mkdir()
        env.update(HERMES_HOME=str(home), HOME=str(home), USERPROFILE=str(home),
                   OPENAI_API_KEY="sk-fake-e2e", HERMES_CHAT_COMPLETIONS_API_KEY="sk-fake-e2e")
        with patch.dict(os.environ, env, clear=True):
            from tests.e2e.core.history._helpers import (
                InProcessSession, NO_BACKGROUND_REVIEW, OFFLINE_CONFIG,
            )
            from tests.fakes.fake_llm_provider import FakeLLMServer, Text, ToolCall, write_hermes_home

            questions = ["First question.", "Follow-up."]
            answers = ["First answer.", "Second answer."]
            def answer(record):
                messages = record["body"]["messages"]
                prompt = next((m["content"] for m in reversed(messages) if m["role"] == "user"), "")
                return Text(dict(zip(questions, answers)).get(prompt, "auxiliary"))

            def responder(record):
                last = record["body"]["messages"][-1]
                if args.fixture_tools and last["role"] == "user" and last["content"] == questions[0]:
                    return ToolCall("fixture_echo", {"text": "Echo result"})
                return answer(record)

            durable_messages = {}

            def observe(record, respond):
                message = record["body"]["messages"][-1]
                role = message["role"]
                if role == "tool" or (role == "user" and message["content"] in questions):
                    rust_db = (root / "rust" / "profiles" / "persona" / "sessions.sqlite3"
                               if args.soul else root / "rust" / "sessions.sqlite3")
                    database = rust_db if rust_db.exists() else home / "state.db"
                    try:
                        with sqlite3.connect(database.as_uri() + "?mode=ro", uri=True) as db:
                            if database == rust_db:
                                values = [json.loads(row[0]) for row in db.execute("SELECT payload FROM messages")]
                                rows = [(item["role"], item["content"], item.get("tool_call_id"))
                                        for item in values if item["role"] == role]
                            else:
                                rows = db.execute(
                                    "SELECT role, content, tool_call_id FROM messages WHERE role = ?", (role,)
                                ).fetchall()
                        durable_messages[id(record)] = (role, message["content"], message.get("tool_call_id")) in rows
                    except sqlite3.Error:
                        durable_messages[id(record)] = False
                return respond(record)

            with ExitStack() as stack:
                if args.fixture_tools:
                    from tests.agent.test_run_agent import _make_tool_defs

                    def echo(name, arguments, *_args, **_kwargs):
                        check_equal("upstream tool name", name, "fixture_echo")
                        return arguments["text"]

                    stack.enter_context(patch("tools.schemas.get_tool_definitions",
                                              return_value=_make_tool_defs("fixture_echo")))
                    stack.enter_context(patch("tools.calls.handle_function_call", side_effect=echo))
                server = stack.enter_context(FakeLLMServer(
                    lambda record: observe(record, responder),
                    aux=lambda record: observe(record, answer), api_key="sk-fake-e2e",
                ))
                write_hermes_home(home, server.base_url,
                                  extra_config=OFFLINE_CONFIG + NO_BACKGROUND_REVIEW)
                soul_text = "Respond as a concise field researcher."
                if args.soul:
                    (home / "SOUL.md").write_text(soul_text + "\n", encoding="utf-8")
                    rust_state = root / "rust"
                    rust_profile = rust_state / "profiles" / "persona"
                    rust_profile.mkdir(parents=True)
                    (rust_profile / "config.yaml").write_text("{}\n", encoding="utf-8")
                    (rust_profile / "SOUL.md").write_text(soul_text + "\n", encoding="utf-8")
                    rust_state.mkdir(exist_ok=True)
                    (rust_state / "SOUL.md").write_text("Wrong profile persona must not leak.\n", encoding="utf-8")
                python = InProcessSession(server.base_url, home, "provider-parity")
                try:
                    results = [python.turn(query)["final_response"] for query in questions]
                finally:
                    python.close()

                requests_before_rust = len(server.requests)
                session = []
                for query, expected in zip(questions, results, strict=True):
                    output = subprocess.check_output([
                        str(binary), "--state-dir", str(root / "rust"), "chat", "-q", query,
                        "--model", "fake-model", "--base-url", server.base_url + "/", "--json",
                        "--api-mode", "chat_completions",
                        *( ["--profile", "persona"] if args.soul else [] ),
                        *session, *(["--stream"] if args.stream else []),
                        *(["--fixture-tools"] if args.fixture_tools else []),
                    ], text=True, timeout=30)
                    event = json.loads(output.splitlines()[-1])
                    check_equal("committed answer", event["response"], expected)
                    session = ["--resume", event["session_id"]]

                rust = server.requests[requests_before_rust:]

                def conversation(record):
                    history = []
                    call_ids = {}
                    for message in record["body"]["messages"]:
                        role = message["role"]
                        if role == "assistant" and message.get("tool_calls"):
                            calls = []
                            for call in message["tool_calls"]:
                                call_ids[call["id"]] = len(call_ids)
                                function = call["function"]
                                calls.append((call_ids[call["id"]], function["name"],
                                              json.loads(function["arguments"])))
                            history.append((role, calls))
                        elif role == "tool":
                            history.append((role, call_ids[message["tool_call_id"]], message["content"]))
                        elif role in {"user", "assistant"}:
                            history.append((role, message["content"]))
                    return history

                python_requests = [req for req in server.requests[:requests_before_rust]
                                   if req["kind"] == "main" and req["body"].get("model") == "fake-model"]
                request_count = 3 if args.fixture_tools else 2
                check_equal("Rust request count", len(rust), request_count)
                check_equal("Python request count", len(python_requests), request_count)

                for expected, actual in zip(python_requests, rust, strict=True):
                    if actual["body"]["messages"][-1]["role"] in {"user", "tool"}:
                        check_equal("Python message durable before provider request", durable_messages.get(id(expected)), True)
                        check_equal("Rust message durable before provider request", durable_messages.get(id(actual)), True)
                    check_equal("provider path", actual["path"], "/v1/chat/completions")
                    check_equal("provider auth", actual["auth"], "Bearer sk-fake-e2e")
                    check_equal("request stream flag", actual["body"]["stream"], args.stream)
                    check_equal("tool declarations present", "tools" in actual["body"], args.fixture_tools)
                    if args.fixture_tools:
                        check_equal("advertised tool", actual["body"]["tools"][0]["function"]["name"],
                                    "fixture_echo")
                    check_equal("model request conversation", conversation(actual), conversation(expected))
                    rust_system = [message for message in actual["body"]["messages"]
                                   if message["role"] == "system"]
                    python_system = [message for message in expected["body"]["messages"]
                                     if message["role"] == "system"]
                    if args.soul:
                        check_equal("Rust leading system role", rust_system[0]["role"], "system")
                        check_equal("Rust profile persona", rust_system[0]["content"],
                                    profile_system_prompt(soul_text, "fake-model", "cli"))
                        check_equal("Python system role", bool(python_system), True)
                        check_equal("Python persona in system prompt",
                                    any(soul_text in message["content"] for message in python_system), True)
                    else:
                        check_equal("Rust without SOUL keeps runtime identity",
                                    rust_system,
                                    [{"role": "system", "content": profile_system_prompt(None, "fake-model", "cli")}])
                resumed = [("user", questions[0])]
                if args.fixture_tools:
                    resumed.extend([("assistant", [(0, "fixture_echo", {"text": "Echo result"})]),
                                    ("tool", 0, "Echo result")])
                resumed.extend([("assistant", answers[0]), ("user", questions[1])])
                check_equal("resumed history", conversation(rust[-1]), resumed)
                if args.soul:
                    rust_db = root / "rust" / "profiles" / "persona" / "sessions.sqlite3"
                    with sqlite3.connect(rust_db.as_uri() + "?mode=ro", uri=True) as db:
                        roles = [json.loads(row[0])["role"] for row in db.execute("SELECT payload FROM messages")]
                    check_equal("profile persona is absent from transcript", "system" in roles, False)

    suffix = " with profile SOUL.md" if args.soul else " without SOUL.md"
    print(f"OpenAI-compatible text turns and resume agree with pinned Python upstream{suffix}.")


if __name__ == "__main__":
    main()
