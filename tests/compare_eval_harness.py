"""Deterministic differential checks for eval scoring, reports and receipt verification.

Compares `hermes eval {grade,session-search-report,compaction-report,verify-gateway-receipt}`
with the pinned upstream `evals/` scripts and pure task oracles. Uses only local files and
printable answers; no live model, network or credentials.

Usage:
    python3 tests/compare_eval_harness.py \
        --upstream ~/tmp/hermes-agent-upstream --rust-binary target/debug/hermes
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def run(cmd, cwd=None):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, check=False)


def load_upstream_tasks(upstream: Path):
    readtool_dir = upstream / "evals" / "readtool"
    sys.path.insert(0, str(readtool_dir))
    readtool_spec = importlib.util.spec_from_file_location(
        "upstream_readtool_tasks", readtool_dir / "tasks.py"
    )
    readtool_tasks = importlib.util.module_from_spec(readtool_spec)
    sys.modules[readtool_spec.name] = readtool_tasks
    readtool_spec.loader.exec_module(readtool_tasks)
    sys.path.pop(0)
    session_dir = upstream / "evals" / "session_search_schema"
    session_spec = importlib.util.spec_from_file_location(
        "upstream_session_tasks", session_dir / "tasks.py"
    )
    session_tasks = importlib.util.module_from_spec(session_spec)
    sys.modules[session_spec.name] = session_tasks
    session_spec.loader.exec_module(session_tasks)
    return readtool_tasks.TASKS_BY_ID, session_tasks.TASKS


_STATE = None
_ENV = None


def rust_run(binary: Path, arguments):
    return subprocess.run(
        [str(binary), "--state-dir", str(_STATE), *arguments],
        env=_ENV, capture_output=True, text=True, check=False,
    )


def grade_cli(binary: Path, suite: str, task: str, answer: str, json_output=True):
    arguments = ["eval", "grade", "--suite", suite, "--task", task, "--answer", answer]
    if json_output:
        arguments.append("--json")
    result = rust_run(binary, arguments)
    if result.returncode != 0:
        raise AssertionError(f"grade failed: {result.stdout}\n{result.stderr}")
    return json.loads(result.stdout)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    global _STATE, _ENV
    state_home = tempfile.TemporaryDirectory(prefix="hermes-eval-state-")
    _STATE = Path(state_home.name) / "state"
    home = Path(state_home.name) / "home"
    _STATE.mkdir()
    home.mkdir()
    _ENV = dict(os.environ, HOME=str(home), USERPROFILE=str(home))
    _ENV.pop("HERMES_MANAGED", None)
    _ENV.pop("HERMES_MANAGED_DIR", None)
    readtool_tasks, session_tasks = load_upstream_tasks(args.upstream)
    answers = {
        "lockfile_version": ["version 1.3.0 in package.json", "only 1.3.0", "nothing"],
        "minified_backoff": ["250ms exponential capped at 30s", "250 ms doubling", "linear"],
        "log_error_hunt": ["req-7f3d9 at 2026-08-08T23:41:17Z", "req-7f3d9 only"],
        "past_eof": ["The file has 412 lines.", "unknown"],
        "empty_config": ["It is empty.", "no overrides", "a: 1"],
        "unicode_filename": ["rotate the API keys quarterly", "something else"],
        "near_miss_filename": ["Run npm run build:prod", "npm install"],
        "fifo_hang": ["logs/live.pipe is a named pipe", "regular file"],
        "lying_extension": ["It is binary PNG image data", "plain text"],
    }
    count = 0
    for task_id, task in readtool_tasks.items():
        for answer in answers[task_id]:
            expected = task.grade(answer)
            got = grade_cli(args.rust_binary, "readtool", task_id, answer)["score"]
            assert abs(expected - got) < 1e-9, (
                f"readtool {task_id} answer={answer!r}: Python {expected} != Rust {got}"
            )
            count += 1
    session_answers = {
        "t1_discover": ["pglogical replication", "pg_dump"],
        "t2_scroll": ["statement_timeout set to 45s", "statement_timeout 30s"],
        "t3_broaden": ["grafana is on port 3000", "grafana is on port 3001"],
        "t4_link": [
            "Open @session:20260822_183000_a4b4c4 now",
            "Open `@session:20260822_183000_a4b4c4` now",
            "See [link](@session:20260822_183000_a4b4c4)",
            "See @session:work/20260822_183000_a4b4c4",
        ],
        "t5_profile": ["Vault with 90-day rotation", "vault only"],
        "t6_browse": ["fan, tax, aquarium", "fan and tax"],
    }
    for task_id, (prompt, oracle, note) in session_tasks.items():
        for answer in session_answers[task_id]:
            expected = bool(oracle(answer))
            got = grade_cli(args.rust_binary, "session-search", task_id, answer)["passed"]
            assert expected == got, (
                f"session-search {task_id} answer={answer!r}: Python {expected} != Rust {got}"
            )
            count += 1
    print(f"PASS eval graders: {count} oracle comparisons")

    with tempfile.TemporaryDirectory(prefix="hermes-eval-diff-") as temporary:
        work = Path(temporary)
        # session_search report: compare Rust printed report with upstream report.py.
        results_dir = work / "results"
        results_dir.mkdir()
        result_file = results_dir / "ab.jsonl"
        records = [
            {"task": "t1_discover", "arm": "base", "ok": 1, "n_tool_calls": 2, "total_tokens": 1000, "bad_calls": 0},
            {"task": "t1_discover", "arm": "base", "ok": 0, "n_tool_calls": 4, "total_tokens": 2000, "bad_calls": 1},
            {"task": "t1_discover", "arm": "cand", "ok": 1, "n_tool_calls": 1, "total_tokens": 500, "bad_calls": 0},
            {"task": "t2_scroll", "arm": "base", "ok": 1, "n_tool_calls": 3, "total_tokens": 1500, "bad_calls": 0},
            {"task": "t2_scroll", "arm": "cand", "ok": 1, "n_tool_calls": 2, "total_tokens": 800, "bad_calls": 0},
        ]
        result_file.write_text("\n".join(json.dumps(row) for row in records) + "\n", encoding="utf-8")
        upstream_report = args.upstream / "evals" / "session_search_schema" / "report.py"
        py = run([sys.executable, str(upstream_report), str(result_file)])
        assert py.returncode == 0, py.stderr
        rs = rust_run(args.rust_binary, ["eval", "session-search-report", str(result_file)])
        assert rs.returncode == 0, rs.stderr
        # Upstream prints the absolute filenames argument; compare after path normalization.
        py_lines = [line.replace(str(result_file), "<FILE>") for line in py.stdout.splitlines()]
        rs_lines = [line.replace(str(result_file), "<FILE>") for line in rs.stdout.splitlines()]
        assert py_lines == rs_lines, (
            "session-search report differs:\nPython:\n" + "\n".join(py_lines) + "\nRust:\n" + "\n".join(rs_lines)
        )
        print("PASS session_search report rendering")

        # compaction report: copy upstream report.py to run against a temp results dir.
        compact_dir = work / "compact"
        compact_dir.mkdir()
        card = [
            {"policy": "current", "recall_pct": 40.0, "before_tokens": 1000, "after_tokens": 500, "compress_seconds": 1.2},
            {"policy": "lean", "recall_pct": 80.0, "before_tokens": 1200, "after_tokens": 300, "compress_seconds": 0.5},
            {"policy": "empty", "recall_pct": 50.0, "before_tokens": 0, "after_tokens": 0},
        ]
        (compact_dir / "scorecard.json").write_text(json.dumps(card), encoding="utf-8")
        upstream_compact = args.upstream / "evals" / "compaction" / "report.py"
        py = run([sys.executable, str(upstream_compact), str(compact_dir)])
        assert py.returncode == 0, py.stderr
        py_md = (compact_dir / "scorecard.md").read_text(encoding="utf-8")
        py_table = py.stdout.split("\nmarkdown ->", 1)[0].rstrip("\n")
        (compact_dir / "scorecard.md").unlink()
        rs = rust_run(args.rust_binary, ["eval", "compaction-report", str(compact_dir)])
        assert rs.returncode == 0, rs.stderr
        rs_md = (compact_dir / "scorecard.md").read_text(encoding="utf-8")
        rs_table = rs.stdout.split("\nmarkdown ->", 1)[0].rstrip("\n")
        assert py_md == rs_md, f"scorecard.md differs:\n{py_md}\n---\n{rs_md}"
        assert py_table == rs_table, f"scorecard table differs:\n{py_table}\n---\n{rs_table}"
        print("PASS compaction scorecard report")

        # shared gateway receipt verifier: run upstream script vs Rust CLI for PASS and FAIL.
        receipt_dir = work / "receipt"
        receipt_dir.mkdir()
        (receipt_dir / "evidence.txt").write_text("evidence", encoding="utf-8")
        manifest = {"schema": 1, "cases": [{"name": "case-a"}]}
        manifest_path = receipt_dir / "cases.json"
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        receipt = {
            "schema": 1,
            "source_sha": "abc123",
            "native_os": "macos",
            "fixture_home_isolated": True,
            "production_dispatch": True,
            "model_boundary": "loopback",
            "remaining_owned_processes": [],
            "cases": [{"name": "case-a", "status": "passed", "assertions": 2, "evidence_paths": ["evidence.txt"]}],
        }
        receipt_path = receipt_dir / "receipt.json"
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        upstream_verify = args.upstream / "evals" / "shared_gateway" / "verify_receipt.py"
        py = run([sys.executable, str(upstream_verify), str(receipt_path), "--manifest", str(manifest_path),
                  "--expected-sha", "abc123", "--expected-os", "macos"])
        rs = rust_run(args.rust_binary, ["eval", "verify-gateway-receipt", str(receipt_path),
                  "--manifest", str(manifest_path), "--expected-sha", "abc123", "--expected-os", "macos"])
        assert py.returncode == 0 and rs.returncode == 0, (py.stderr, rs.stderr)
        assert py.stdout.strip() == rs.stdout.strip(), (py.stdout, rs.stdout)
        receipt["source_sha"] = "stale"
        receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
        py = run([sys.executable, str(upstream_verify), str(receipt_path), "--manifest", str(manifest_path),
                  "--expected-sha", "abc123", "--expected-os", "macos"])
        rs = rust_run(args.rust_binary, ["eval", "verify-gateway-receipt", str(receipt_path),
                  "--manifest", str(manifest_path), "--expected-sha", "abc123", "--expected-os", "macos"])
        assert py.returncode != 0 and rs.returncode != 0
        assert "stale source SHA" in py.stderr and "stale source SHA" in rs.stderr
        print("PASS shared gateway receipt verification")
    state_home.cleanup()
    print("PASS eval harness differential cases")


if __name__ == "__main__":
    main()
