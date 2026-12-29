"""Compare native todo_list calls across CLI resume with the pinned Python tool."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def invoke(binary, state, *args):
    return subprocess.run(
        [binary, "--state-dir", str(state), *args],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )


def run_turn(binary, state, fixture, args, resume=None):
    fixture.write_text(
        json.dumps(
            [
                {
                    "reply": {
                        "type": "tool_calls",
                        "calls": [
                            {"id": "todo-1", "name": "todo_list", "arguments": args}
                        ],
                    }
                },
                {"reply": {"type": "text", "chunks": ["done"]}},
            ]
        ),
        encoding="utf-8",
    )
    options = ["--resume", resume] if resume else []
    output = invoke(
        binary, state, "chat", "-q", "update my tasks", "--fixture",
        str(fixture), "--toolset", "todo", "--json", *options,
    ).stdout
    committed = json.loads(output.splitlines()[-1])
    return committed["session_id"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", type=Path, required=True)
    parser.add_argument("--rust-binary", type=Path, required=True)
    args = parser.parse_args()
    sys.path.insert(0, str(args.upstream.resolve()))
    from agent.conversation_loop import _invalid_tool_name_error_content
    from tools.todo_tool import TodoStore, todo_tool

    binary = str(args.rust_binary.resolve())
    operations = [
        {},
        {"todos": [
            {"id": "a", "content": "Inspect", "status": "pending"},
            {"id": "b", "content": "Verify", "status": "IN_PROGRESS"},
        ]},
        {"todos": [
            {"id": "b", "status": "completed"},
            {"id": "c", "content": "Publish", "parent": "a", "status": "in_progress"},
        ], "merge": True},
        {"todos": [
            {"id": "a", "status": "completed"},
            {"id": "broken", "content": " "},
        ], "merge": True},
        {},
        {"todos": [
            {"id": "a", "content": "First", "status": "pending", "parent": "b"},
            {"id": "b", "content": "Second", "status": "pending", "parent": "a"},
            {"id": "c", "content": "Third", "status": "pending", "parent": "gone"},
        ]},
        {"todos": [
            {"id": "a", "content": "First", "status": "pending", "parent": "b"},
        ], "merge": True},
        {"todos": [{"id": str(i), "content": f"Task {i}", "status": "pending"} for i in range(260)]},
        {"todos": []},
        {},
    ]
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        state, fixture = root / "state", root / "fixture.json"
        store = TodoStore()
        session = None
        for op in operations:
            expected = json.loads(todo_tool(store=store, **op))
            session = run_turn(binary, state, fixture, op, resume=session)
            transcript = json.loads(invoke(binary, state, "transcript", session).stdout)
            actual = json.loads(transcript[-2]["content"])
            assert actual == expected, (op, expected, actual)

        other = run_turn(binary, state, fixture, {})
        transcript = json.loads(invoke(binary, state, "transcript", other).stdout)
        assert json.loads(transcript[-2]["content"]) == json.loads(todo_tool(store=TodoStore()))

        disabled = invoke(
            binary, state, "chat", "-q", "try an unavailable tool",
            "--fixture", str(fixture), "--json",
        )
        committed = json.loads(disabled.stdout.splitlines()[-1])
        transcript = json.loads(
            invoke(binary, state, "transcript", committed["session_id"]).stdout
        )
        blocked = transcript[-2]
        assert blocked["tool_call_id"] == "todo-1"
        assert blocked["effect_disposition"] == "none"
        assert json.loads(blocked["content"]) == {
            "error": _invalid_tool_name_error_content("todo_list", ["fixture_echo"])
        }

    print("Native todo_list results, session resume, and session isolation agree with pinned Python.")


if __name__ == "__main__":
    main()
