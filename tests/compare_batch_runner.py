"""Deterministically compare Rust batch-runner replay with the pinned upstream runner.

Imports upstream `batch_runner.py` with stubs for optional UI/agent imports, patches
`_process_single_prompt` to return the same scripted results as the Rust `--results-fixture`,
and compares emitted batch rows, tombstone handling, merge output, and projected statistics.
No live model, network or credentials.

Usage:
    python3 tests/compare_batch_runner.py \
        --upstream ~/tmp/hermes-agent-upstream --rust-binary target/debug/hermes
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import types
from pathlib import Path

STUB_TOOLS = ["terminal", "read_file", "write_file"]


def _stub_module(name: str, **attrs) -> types.ModuleType:
    module = types.ModuleType(name)
    for key, value in attrs.items():
        setattr(module, key, value)
    sys.modules[name] = module
    return module


def load_upstream(upstream: Path):
    sys.path.insert(0, str(upstream))
    _stub_module("hermes_bootstrap")
    _stub_module("fire", Fire=lambda *a, **k: None)
    _stub_module("rich")
    _stub_module("rich.progress", Progress=object, SpinnerColumn=object, TextColumn=object,
                 BarColumn=object, TaskProgressColumn=object, TimeElapsedColumn=object,
                 TimeRemainingColumn=object, MofNCompleteColumn=object)
    _stub_module("rich.console", Console=object)
    agent_pkg = types.ModuleType("agent")
    agent_pkg.__path__ = [str(upstream / "agent")]
    sys.modules["agent"] = agent_pkg
    _stub_module("agent.conversation_compression_checkpoint",
                 checkpoint_required_from_config=lambda: False)
    _stub_module("agent.trajectory", redact_trajectory_value=lambda value: value)
    tools_pkg = types.ModuleType("tools")
    tools_pkg.__path__ = [str(upstream / "tools")]
    sys.modules["tools"] = tools_pkg
    _stub_module("tools.schemas", get_all_tool_names=lambda: list(STUB_TOOLS))
    _stub_module("run_agent", AIAgent=object)
    _stub_module(
        "toolset_distributions",
        list_distributions=lambda: {"default": {"description": "stub", "toolsets": {"terminal": 100}}},
        sample_toolsets_from_distribution=lambda name: ["terminal"],
        validate_distribution=lambda name: name == "default",
    )
    _stub_module(
        "utils",
        atomic_json_write=lambda path, data: Path(path).write_text(json.dumps(data), encoding="utf-8"),
    )
    spec = importlib.util.spec_from_file_location(
        "upstream_batch_runner", upstream / "batch_runner.py"
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules["upstream_batch_runner"] = module
    spec.loader.exec_module(module)
    return module


def project_row(row: dict) -> dict:
    projected = {
        key: row.get(key)
        for key in (
            "prompt_index", "conversations", "metadata", "completed", "partial",
            "api_calls", "toolsets_used",
        )
    }
    projected["tool_stats"] = {
        tool: row.get("tool_stats", {}).get(tool) for tool in STUB_TOOLS
    }
    projected["tool_error_counts"] = {
        tool: row.get("tool_error_counts", {}).get(tool) for tool in STUB_TOOLS
    }
    return projected


def python_rows(output_dir: Path):
    rows = {}
    for path in sorted(output_dir.glob("batch_*.jsonl")):
        rows[path.name] = [
            json.loads(line)
            for line in path.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    module = load_upstream(args.upstream)

    dataset_entries = [{"prompt": "alpha"}, {"prompt": "beta"}]
    results = {
        0: {
            "success": True,
            "trajectory": [
                {"from": "human", "value": "alpha"},
                {"from": "gpt", "value": "<REASONING_SCRATCHPAD> plan"},
            ],
            "reasoning_stats": {
                "total_assistant_turns": 1,
                "turns_with_reasoning": 1,
                "turns_without_reasoning": 0,
                "has_any_reasoning": True,
            },
            "tool_stats": {
                "terminal": {"count": 1, "success": 1, "failure": 0},
            },
            "metadata": {"batch_num": 0, "timestamp": "2026-01-01T00:00:00", "model": "fixture"},
            "completed": True,
            "partial": False,
            "api_calls": 2,
            "toolsets_used": ["terminal"],
        },
        1: {
            "success": True,
            "trajectory": [
                {"from": "human", "value": "beta"},
                {"from": "gpt", "value": "plain answer"},
            ],
            "reasoning_stats": {
                "total_assistant_turns": 1,
                "turns_with_reasoning": 0,
                "turns_without_reasoning": 1,
                "has_any_reasoning": False,
            },
            "tool_stats": {},
            "metadata": {},
            "completed": True,
            "partial": False,
            "api_calls": 1,
            "toolsets_used": [],
        },
    }
    module._process_single_prompt = lambda index, data, batch_num, config: results[index]

    with tempfile.TemporaryDirectory(prefix="hermes-batch-diff-") as temporary:
        work = Path(temporary)
        py_out = work / "py-out"
        py_out.mkdir()
        config = {"verbose": False}
        worker_results = []
        for batch_num, entry in enumerate(dataset_entries):
            worker_results.append(
                module._process_batch_worker(
                    (batch_num, [(batch_num, entry)], str(py_out), set(), config)
                )
            )
        py_rows_by_file = python_rows(py_out)
        py_tombstones = [
            row for row in py_rows_by_file["batch_1.jsonl"] if row.get("discarded")
        ]
        assert len(py_tombstones) == 1 and py_tombstones[0]["prompt"] == "beta"
        runner = module.BatchRunner.__new__(module.BatchRunner)
        runner.output_dir = py_out
        kept, files_found = runner._combine_batch_files()
        py_merged = [
            json.loads(line)
            for line in (py_out / "trajectories.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]

        # Build the same dataset + results fixture for the Rust CLI.
        dataset = work / "dataset.jsonl"
        dataset.write_text(
            "\n".join(json.dumps(entry) for entry in dataset_entries) + "\n",
            encoding="utf-8",
        )
        fixture = work / "results.json"
        fixture.write_text(json.dumps({str(key): value for key, value in results.items()}), encoding="utf-8")
        rs_out = work / "rs-out"
        state = work / "state"
        home = work / "home"
        state.mkdir(exist_ok=True)
        home.mkdir(exist_ok=True)
        env = dict(os.environ, HOME=str(home), USERPROFILE=str(home))
        env.pop("HERMES_MANAGED", None)
        env.pop("HERMES_MANAGED_DIR", None)
        run = subprocess.run(
            [
                str(args.rust_binary), "--state-dir", str(state), "eval", "batch-run",
                "--dataset-file", str(dataset),
                "--batch-size", "1",
                "--run-name", "diff-run",
                "--model", "fixture",
                "--output-dir", str(rs_out),
                "--results-fixture", str(fixture),
            ],
            env=env,
            capture_output=True, text=True, check=False,
        )
        if run.returncode != 0:
            raise AssertionError(f"rust batch-run failed: {run.stdout}\n{run.stderr}")
        rs_rows_by_file = python_rows(rs_out)
        assert sorted(rs_rows_by_file) == sorted(py_rows_by_file), (rs_rows_by_file, py_rows_by_file)
        for name in sorted(py_rows_by_file):
            py_rows = py_rows_by_file[name]
            rs_rows = rs_rows_by_file[name]
            if name == "batch_1.jsonl":
                # Tombsone rows are byte-shape identical after JSON parsing.
                assert py_rows == rs_rows, f"{name}: Python {py_rows} != Rust {rs_rows}"
                continue
            assert len(py_rows) == len(rs_rows), name
            for index, (py_row, rs_row) in enumerate(zip(py_rows, rs_rows)):
                assert project_row(py_row) == project_row(rs_row), (
                    f"{name}[{index}] differs:\nPython: {json.dumps(project_row(py_row), sort_keys=True)}\n"
                    f"Rust:   {json.dumps(project_row(rs_row), sort_keys=True)}"
                )
        rs_merged = [
            json.loads(line)
            for line in (rs_out / "trajectories.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        assert len(py_merged) == len(rs_merged) == kept
        for py_row, rs_row in zip(py_merged, rs_merged):
            assert project_row(py_row) == project_row(rs_row)
        assert files_found == 2

        stats = json.loads((rs_out / "statistics.json").read_text(encoding="utf-8"))
        assert stats["run_name"] == "diff-run"
        assert stats["distribution"] == "default"
        assert stats["total_prompts"] == 2
        assert stats["total_batches"] == 2
        assert stats["batch_size"] == 1
        assert stats["model"] == "fixture"
        assert stats["discarded_no_reasoning"] == 1
        assert stats["reasoning_statistics"]["total_assistant_turns"] == 1
        assert stats["reasoning_statistics"]["turns_with_reasoning"] == 1
        assert stats["reasoning_statistics"]["turns_without_reasoning"] == 0
        # Projected total tool stats match the upstream worker totals.
        expected_counts = {"count": 1, "success": 1, "failure": 0}
        assert stats["tool_statistics"]["terminal"]["count"] == expected_counts["count"]
        assert stats["tool_statistics"]["terminal"]["success"] == expected_counts["success"]
        assert stats["tool_statistics"]["terminal"]["failure"] == expected_counts["failure"]
        assert stats["tool_statistics"]["terminal"]["success_rate"] == 100.0
        assert stats["tool_statistics"]["terminal"]["failure_rate"] == 0.0
        checkpoint = json.loads((rs_out / "checkpoint.json").read_text(encoding="utf-8"))
        assert checkpoint["run_name"] == "diff-run"
        assert checkpoint["completed_prompts"] == [0, 1]
        assert checkpoint["batch_stats"]["0"]["processed"] == 1
        assert checkpoint["batch_stats"]["1"]["discarded_no_reasoning"] == 1

        # Upstream content scan matches Rust resume skip-all behavior.
        py_runner = module.BatchRunner.__new__(module.BatchRunner)
        py_runner.output_dir = py_out
        py_runner.dataset = dataset_entries
        py_completed = py_runner._scan_completed_prompts_by_content()
        assert py_completed == {"alpha", "beta"}
        py_remaining, py_skipped = py_runner._filter_dataset_by_completed(py_completed)
        assert py_remaining == [] and py_skipped == [0, 1]
        resumed = subprocess.run(
            [
                str(args.rust_binary), "--state-dir", str(state), "eval", "batch-run",
                "--dataset-file", str(dataset),
                "--batch-size", "1",
                "--run-name", "diff-run",
                "--model", "fixture",
                "--output-dir", str(rs_out),
                "--results-fixture", str(fixture),
                "--resume",
            ],
            env=env,
            capture_output=True, text=True, check=False,
        )
        assert resumed.returncode == 0, resumed.stderr
        assert "All prompts have already been processed!" in resumed.stdout
        print("PASS batch runner rows, tombstones, merge, stats and resume")
    print("PASS batch runner differential cases")


if __name__ == "__main__":
    main()
