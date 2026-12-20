"""Compare workspace reads and searches against pinned Python Hermes."""

import argparse
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

from compare_profile_selection import run
from compare_scripted_turn import UPSTREAM, check_equal

PYTHON_READ = """
import concurrent.futures.thread
import json
from pathlib import Path
import sys
from tools.file_tools import read_file_tool, search_tool
calls = json.loads(sys.argv[1])
print(json.dumps([
    json.loads((search_tool if 'target' in call else read_file_tool)(
        **call, task_id='dedup' if Path(call["path"]).name == "dedup.txt" else f'file-parity-{index}'))
    for index, call in enumerate(calls)
]))
"""


def compare(upstream, binary, root):
    project = root / "project"
    project.mkdir()
    (project / "notes.txt").write_bytes("\ufeffalpha\r\n\r\nδ\nlast".encode())
    (project / "empty.txt").touch()
    (project / "dedup.txt").write_bytes(b"first\nsecond\n")
    (project / "conflict.txt").write_bytes(b"<<<<<<< ours\none\n=======\ntwo\n>>>>>>> theirs\n")
    (project / "large.txt").write_bytes((b"x" * 1000 + b"\n") * 700)
    (project / "wide.txt").write_bytes(("x" * 2000 + "\n").encode() * 70)
    (project / "long.txt").write_bytes(("x" * 2600 + "\nsecond\n").encode())
    (project / "headers.txt").write_text(
        "Authorization: Bearer DemoOpaque1234567890\n"
        "pRoXy-AuthoriZation: Basic short\n"
        "x-api-key: synthetic-value\n"
        "Set-Cookie: sid=synthetic; Path=/\n"
        "Authorization: Bearer ${DEMO_KEY}\n"
        "Cookie: browser feature\n",
        encoding="utf-8",
    )
    (project / "provider.txt").write_text(
        f"token=ghp_{'Ab1c' * 10}\n"
        f"bare sk-{'De2f' * 10}\n"
        f"build-ghp_{'Gh3i' * 10}\n"
        f"Authorization: Bearer ghp_{'Ab1c' * 10}\n"
        f"Slack xoxb-{'Jk4l' * 6}\n"
        "build-sk-not-for-production\n",
        encoding="utf-8",
    )
    (project / "keys.txt").write_text(
        "before\n-----BEGIN OPENSSH PRIVATE KEY-----\n"
        "SyntheticKeyMaterialNotValidBase64000000000000==\n"
        "-----END OPENSSH PRIVATE KEY-----\nafter\n",
        encoding="utf-8",
    )
    listing = project / "listing"
    listing.mkdir()
    (listing / "subdirectory").mkdir()
    (listing / "file.txt").write_text("text", encoding="utf-8")
    if os.name == "posix":
        (listing / "two\nrows").touch()
        (listing / "link").symlink_to("file.txt")
    capped = project / "capped"
    capped.mkdir()
    for index in range(503):
        (capped / f"f{index:03}").touch()
    search = project / "search"
    (search / "subtree").mkdir(parents=True)
    (search / "other.txt").write_text("needle in other text\n", encoding="utf-8")
    (search / "top.rs").write_text("needle needle\nsecond needle\nnone", encoding="utf-8")
    (search / "subtree" / "nested.rs").write_text("uppercase NEEDLE\n", encoding="utf-8")
    (search / "matches.txt").write_text(
        "match first\n"
        "not this line\n"
        "  match indented\n"
        f"match token ghp_{'Ab1c' * 10}\n"
        "match fourth\n"
        "match fifth   \n"
        "match sixth",
        encoding="utf-8",
    )
    cases = [
        {"path": "notes.txt", "offset": 1, "limit": 2},
        {"path": "notes.txt", "offset": 2, "limit": 9},
        {"path": "notes.txt", "offset": -2, "limit": 1},
        {"path": "notes.txt", "offset": -100, "limit": 9},
        {"path": "notes.txt", "offset": 99},
        {"path": "empty.txt"},
        {"path": "long.txt"},
        {"path": "wide.txt"},
        {"path": "headers.txt"},
        {"path": "provider.txt"},
        {"path": "keys.txt"},
        {"path": "listing"},
        {"path": "capped"},
        {"path": "."},
        {"path": "search", "target": "files", "pattern": "*.rs"},
        {"path": "search", "target": "files", "pattern": "subtree"},
        {"path": "search", "target": "files", "pattern": "*.missing"},
        {"path": "search/top.rs", "target": "files", "pattern": "*.rs"},
        {"path": "search/top.rs", "target": "files", "pattern": "*.missing"},
        {"path": "search/top.rs", "target": "files", "pattern": "*.rs", "offset": 1},
        {"path": "search", "target": "content", "pattern": "(?i)needle", "output_mode": "files_only"},
        {"path": "search", "target": "content", "pattern": "(?i)needle", "output_mode": "count", "file_glob": "*.rs"},
        {"path": "search", "target": "content", "pattern": "missing", "output_mode": "count"},
        {"path": "search/top.rs", "target": "content", "pattern": "needle", "output_mode": "count"},
        {"path": "search/top.rs", "target": "content", "pattern": "needle", "output_mode": "count", "offset": 1},
        {"path": "search/matches.txt", "target": "content", "pattern": "match", "offset": 1, "limit": 2},
        {"path": "search/matches.txt", "target": "content", "pattern": "match"},
        {"path": "search/matches.txt", "target": "content", "pattern": "indented|fourth", "context": 1},
        {"path": "search/matches.txt", "target": "content", "pattern": "indented|fourth", "context": 1, "offset": 1, "limit": 2},
        *[{"path": "dedup.txt"} for _ in range(3)],
        {"path": "conflict.txt"},
        {"path": "conflict.txt", "limit": 2},
        {"path": "large.txt"},
        {"path": "large.txt", "limit": 20},
    ]
    calls = [
        {"id": str(index), "name": "search_files" if "target" in case else "read_file", "arguments": case}
        for index, case in enumerate(cases)
    ]
    fixture = root / "replies.json"
    fixture.write_text(json.dumps([
        {"reply": {"type": "tool_calls", "calls": calls}},
        {"reply": {"type": "text", "chunks": ["Done."]}},
    ]), encoding="utf-8")
    state = root / "state"
    events = run(binary, "--state-dir", state, "chat", "-q", "read files",
                 "--fixture", fixture, "--toolset", "file", "--workspace", project, "--json")
    committed = json.loads(events.splitlines()[-1])
    transcript = json.loads(run(binary, "--state-dir", state, "transcript", committed["session_id"]))
    actual = [json.loads(message["content"]) for message in transcript if message["role"] == "tool"]

    python_home = root / "python"
    python_home.mkdir()
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
    env.update(HERMES_HOME=str(python_home), HOME=str(python_home), USERPROFILE=str(python_home))
    reference = [dict(case, path=str(project / case["path"])) for case in cases]
    expected = json.loads(run(sys.executable, "-c", PYTHON_READ, json.dumps(reference), cwd=upstream, env=env))
    check_equal("result count", len(actual), len(expected))
    for case, result, baseline in zip(cases, actual, expected):
        if baseline.get("dedup") or baseline.get("already_read"):
            baseline["path"] = str(Path(baseline["path"]).relative_to(project))
        if case.get("target") == "content":
            baseline.pop("complete", None)
            result.pop("complete", None)
        for match in baseline.get("matches", []):
            match["path"] = str(Path(match["path"]).relative_to(project))
        if "matches_text" in baseline:
            baseline["matches_text"] = "\n".join(
                str(Path(line).relative_to(project)) if not line.startswith("  ") else line
                for line in baseline["matches_text"].split("\n")
            )
        if "counts" in baseline:
            baseline["counts"] = {str(Path(path).relative_to(project)): count for path, count in baseline["counts"].items()}
        if "files" in baseline:
            baseline["files"] = sorted(str(Path(path).relative_to(project)) for path in baseline["files"])
            result["files"] = sorted(result["files"])
        check_equal(case, result, baseline)
    return len(cases)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", run("git", "-C", upstream, "rev-parse", "HEAD"), UPSTREAM)
    with TemporaryDirectory(prefix="hermes-read-file-parity-") as directory:
        count = compare(upstream, binary, Path(directory).resolve())
    print(f"{count} workspace read and search cases agree with pinned Python Hermes.")


if __name__ == "__main__":
    main()
