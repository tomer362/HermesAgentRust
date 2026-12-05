"""Compare approval settings applied to a workspace write with pinned Python Hermes.

Python decides through ``approval.gate._run_approval_gate`` in a single-query
session (the gate the file tools use for approval-required writes). Rust runs
``write_file`` through ``hermes chat -q``. Only approve versus refuse is
compared: upstream does not gate ordinary workspace writes and Rust refuses
them without an approving setting, and each side words its own refusal.
"""

import argparse
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

from compare_profile_selection import run
from compare_scripted_turn import UPSTREAM, check_equal

REFERENCE = """
import json
from approval import gate
result = gate._run_approval_gate(
    pattern_key="workspace_write", description="write", display_target="<write>",
    autoapprove_log_prefix="workspace_write", fail_closed_when_no_human=True)
print(json.dumps({"approved": bool(result.get("approved"))}))
"""

CASES = [
    ("{}", None),
    ("approvals: {mode: smart}", None),
    ("approvals: {mode: manual}", None),
    ("approvals: {mode: off}", None),
    ("approvals: {mode: false}", None),
    ("approvals: {cron_mode: approve, unattended_mode: approve}", None),
    ("approvals: {single_query_mode: approve}", None),
    ("approvals: {single_query_mode: off}", None),
    ('approvals: {single_query_mode: "off"}', None),
    ('approvals: {mode: manual, single_query_mode: " ALLOW "}', None),
    ("approvals: {single_query_mode: yes}", None),
    ("{}", "1"),
    ("{}", "on"),
    ("{}", "0"),
    ("{}", "maybe"),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", run("git", "-C", upstream, "rev-parse", "HEAD"), UPSTREAM)
    with TemporaryDirectory(prefix="hermes-write-gate-") as directory:
        root = Path(directory)
        python, rust, work = root / "python", root / "rust", root / "work"
        for path in (python, rust, work):
            path.mkdir()
        replies = root / "replies.json"
        replies.write_text(json.dumps([
            {"reply": {"type": "tool_calls", "calls": [{
                "id": "w", "name": "write_file",
                "arguments": {"path": "notes.txt", "content": "x"}}]}},
            {"reply": {"type": "text", "chunks": ["done"]}},
        ]), encoding="utf-8")
        base = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "WINDIR") if key in os.environ}
        for config, yolo in CASES:
            (python / "config.yaml").write_text(config, encoding="utf-8")
            (rust / "config.yaml").write_text(config, encoding="utf-8")
            env = dict(base, HERMES_HOME=str(python), HOME=str(python), USERPROFILE=str(python),
                       HERMES_SINGLE_QUERY_SESSION="1")
            if yolo is not None:
                env["HERMES_YOLO_MODE"] = yolo
            expected = json.loads(run(sys.executable, "-c", REFERENCE, cwd=upstream, env=env))
            target = work / "notes.txt"
            target.unlink(missing_ok=True)
            env = dict(base, HOME=str(work), USERPROFILE=str(work))
            if yolo is not None:
                env["HERMES_YOLO_MODE"] = yolo
            run(binary, "--state-dir", rust, "chat", "-q", "go", "--fixture", replies,
                "--toolset", "file", "--workspace", work, env=env)
            check_equal(f"{config!r} yolo={yolo!r}", {"approved": target.exists()}, expected)
    print(f"{len(CASES)} workspace write approval cases agree with pinned Python Hermes.")


if __name__ == "__main__":
    main()
