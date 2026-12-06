"""Compare V4A multi-file patches (`patch` argument) with pinned Python Hermes.

Every case runs in its own subdirectory of a fresh workspace. The native
binary receives workspace-relative headers; the pinned Python tool receives the
same headers prefixed with the absolute reference directory. Tool output
(with that prefix normalized) and the final file trees must match.
"""

import argparse
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

from compare_profile_selection import run
from compare_scripted_turn import UPSTREAM, check_equal
from compare_write_file import reference_env, run_rust

REFERENCE = """
import concurrent.futures.thread
import json
import sys
from tools.file_tools import patch_tool
results = []
for patch in json.loads(sys.argv[1]):
    results.append(json.loads(patch_tool(patch=patch, task_id="patch-v4a-parity")))
print(json.dumps(results))
"""

STAGING = ".hermes-stage"
BEGIN, END = "*** Begin Patch\n", "*** End Patch"

# name -> (files, patch). "§/" stands for the workspace root in headers.
CASES = {
    "all_four_operations": (
        {"a.txt": b"one\ntwo\nthree\n", "gone.txt": b"bye\nnow\n", "old.txt": b"keep\n"},
        BEGIN + "*** Update File: §/a.txt\n@@ one @@\n-two\n+TWO\n"
        "*** Add File: §/sub/dir/new.txt\n+hi\n+there\n"
        "*** Delete File: §/gone.txt\n*** Move File: §/old.txt -> §/moved.txt\n" + END,
    ),
    "validation_is_all_or_nothing": (
        {"a.txt": b"one\n", "b.txt": b"two\n"},
        BEGIN + "*** Update File: §/a.txt\n-one\n+ONE\n*** Update File: §/b.txt\n-missing\n+x\n"
        "*** Add File: §/a.txt\n+boom\n*** Delete File: §/nope.txt\n" + END,
    ),
    "update_missing_file": ({}, BEGIN + "*** Update File: §/x.txt\n-a\n+b\n" + END),
    "update_directory": ({"d/x.txt": b"x\n"}, BEGIN + "*** Update File: §/d\n-a\n+b\n" + END),
    "move_onto_existing": (
        {"a.txt": b"one\n", "b.txt": b"two\n"},
        BEGIN + "*** Move File: §/a.txt -> §/b.txt\n" + END,
    ),
    "move_missing_source": ({}, BEGIN + "*** Move File: §/a.txt -> §/b.txt\n" + END),
    "move_then_update": (
        {"a.txt": b"one\n"},
        BEGIN + "*** Move File: §/a.txt -> §/b.txt\n*** Update File: §/b.txt\n-one\n+two\n" + END,
    ),
    "delete_then_add": (
        {"a.txt": b"old\n"},
        BEGIN + "*** Delete File: §/a.txt\n*** Add File: §/a.txt\n+fresh\n" + END,
    ),
    "context_only": ({"a.txt": b"one\n"}, BEGIN + "*** Update File: §/a.txt\n one\n" + END),
    "update_without_hunks": ({"a.txt": b"one\n"}, BEGIN + "*** Update File: §/a.txt\n" + END),
    "empty_body": ({}, BEGIN + END),
    "addition_only_with_hint": (
        {"a.txt": b"head\nbody\n"},
        BEGIN + "*** Update File: §/a.txt\n@@ head @@\n+after head\n" + END,
    ),
    "addition_only_appends": (
        {"a.txt": b"head\nbody\n"},
        BEGIN + "*** Update File: §/a.txt\n+tail\n" + END,
    ),
    "addition_only_ambiguous_hint": (
        {"a.txt": b"x\nx\n"},
        BEGIN + "*** Update File: §/a.txt\n@@ x @@\n+y\n" + END,
    ),
    "addition_only_missing_hint": (
        {"a.txt": b"x\n"},
        BEGIN + "*** Update File: §/a.txt\n@@ nowhere @@\n+y\n" + END,
    ),
    "line_trimmed_hunk": (
        {"a.txt": b"  fn greet() {\n    return 1;   \n}\n"},
        BEGIN + "*** Update File: §/a.txt\n fn greet() {\n-  return 1;\n+  return 2;\n }\n" + END,
    ),
    "already_applied_hunk_is_skipped": (
        {"a.txt": b"prefix target value is here suffix\nother\n"},
        BEGIN + "*** Update File: §/a.txt\n-missing target anchor\n+target value is here\n"
        "*** Update File: §/a.txt\n-other\n+changed\n" + END,
    ),
    "hint_window_disambiguates": (
        {"a.txt": ("dup\n" + "f\n" * 1500 + "tailmark\n").encode()},
        BEGIN + "*** Update File: §/a.txt\n@@ tailmark @@\n+dup extra\n"
        "*** Update File: §/a.txt\n@@ dup @@\n-dup\n+DUP\n" + END,
    ),
    "ambiguous_hint_window_text": (
        {"a.txt": b"dup\n" + b"f\n" * 1500 + b"dup\n"},
        BEGIN + "*** Update File: §/a.txt\n@@ dup @@\n-dup\n+DUP\n" + END,
    ),
    "ambiguous_hunk": (
        {"a.txt": b"dup\nmid\ndup\n"},
        BEGIN + "*** Update File: §/a.txt\n-dup\n+DUP\n" + END,
    ),
    "crlf_update": (
        {"a.txt": b"one\r\ntwo\r\n"},
        BEGIN + "*** Update File: §/a.txt\n-two\n+TWO\n" + END,
    ),
    "crlf_patch_text": (
        {"a.txt": b"one\ntwo\n"},
        (BEGIN + "*** Update File: §/a.txt\n-two\n+TWO\n" + END).replace("\n", "\r\n"),
    ),
    "no_markers": (
        {"a.txt": b"one\ntwo\n"},
        "*** Update File: §/a.txt\n-two\n+TWO\n",
    ),
    "empty_add": ({}, BEGIN + "*** Add File: §/empty.txt\n" + END),
    "add_with_context_and_hunks": (
        {},
        BEGIN + "*** Add File: §/n.txt\n+a\n@@ x @@\n+b\n \n+c\n" + END,
    ),
    "no_trailing_newline_diff": (
        {"a.txt": b"one\ntwo"},
        BEGIN + "*** Update File: §/a.txt\n-one\n+ONE\n" + END,
    ),
    "delete_empty_file": ({"e.txt": b""}, BEGIN + "*** Delete File: §/e.txt\n" + END),
    "same_file_two_updates": (
        {"a.txt": b"one\ntwo\nthree\n"},
        BEGIN + "*** Update File: §/a.txt\n-one\n+1\n*** Update File: §/a.txt\n-three\n+3\n" + END,
    ),
    "blank_hunk_pattern": (
        {"a.txt": b"one\n"},
        BEGIN + "*** Update File: §/a.txt\n \n+x\n" + END,
    ),
}

# Known deliberate divergences, asserted separately in `divergences`.
DIVERGENT = {
    "structured_syntax_error": (
        {"a.txt": b"one\n", "d.json": b'{"n":1}\n'},
        BEGIN + "*** Update File: §/a.txt\n-one\n+two\n*** Update File: §/d.json\n-1\n+]\n" + END,
    ),
}


def tree(base):
    files = {}
    for path in sorted(base.rglob("*")):
        if STAGING in path.parts:
            continue
        files[path.relative_to(base).as_posix()] = None if path.is_dir() else path.read_bytes()
    return files


def normalize(value, base):
    text = json.dumps(value, sort_keys=True, ensure_ascii=False)
    return json.loads(text.replace(base.replace("\\", "\\\\"), "WORKSPACE").replace(base, "WORKSPACE"))


def prepare(root, cases):
    for directory in (root / "workspace", root / "reference"):
        directory.mkdir()
        for name, (files, _) in cases.items():
            for relative, content in files.items():
                path = directory / name / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(content)
            (directory / name).mkdir(exist_ok=True)


def execute(upstream, binary, root, cases):
    prepare(root, cases)
    workspace, reference = root / "workspace", root / "reference"
    rust_calls = [
        {"id": str(index), "name": "patch",
         "arguments": {"patch": patch.replace("§/", f"{name}/")}}
        for index, (name, (_, patch)) in enumerate(cases.items())
    ]
    actual = run_rust(binary, root, workspace, rust_calls)
    python_patches = [patch.replace("§/", f"{reference}/{name}/")
                      for name, (_, patch) in cases.items()]
    expected = json.loads(run(sys.executable, "-c", REFERENCE, json.dumps(python_patches),
                              cwd=upstream, env=reference_env(root)))
    return actual, expected


def comparable(result, base):
    result = normalize(result, base)
    for key in ("lint", "_warning", "lsp_diagnostics"):
        result.pop(key, None)
    return result


def compare(upstream, binary, root):
    actual, expected = execute(upstream, binary, root, CASES)
    workspace, reference = root / "workspace", root / "reference"
    for name, rust, python in zip(CASES, actual, expected):
        check_equal(f"{name} output", comparable(rust, str(workspace)),
                    comparable(python, str(reference)))
    check_equal("file trees", tree(workspace), tree(reference))


def divergences(upstream, binary, root):
    actual, expected = execute(upstream, binary, root, DIVERGENT)
    workspace, reference = root / "workspace", root / "reference"
    check_equal("pinned Python applies the first file before its syntax gate fails",
                (reference / "structured_syntax_error" / "a.txt").read_bytes(), b"two\n")
    check_equal("pinned Python reports an apply-phase failure",
                expected[0]["error"].startswith("Apply phase failed"), True)
    check_equal("native refuses the whole patch before writing",
                actual[0]["error"].startswith("Patch validation failed (no files were modified)"), True)
    check_equal("native left the first file untouched",
                (workspace / "structured_syntax_error" / "a.txt").read_bytes(), b"one\n")
    check_equal("native left the JSON file untouched",
                (workspace / "structured_syntax_error" / "d.json").read_bytes(), b'{"n":1}\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", run("git", "-C", upstream, "rev-parse", "HEAD"), UPSTREAM)
    for check in (compare, divergences):
        with TemporaryDirectory(prefix="hermes-patch-v4a-parity-") as directory:
            check(upstream, binary, Path(directory).resolve())
    print(f"{len(CASES)} V4A patch cases match pinned Python; syntax-gate ordering is a documented divergence.")


if __name__ == "__main__":
    main()
