"""Deterministically compare Rust trajectory compression with the pinned upstream module.

Loads the pinned `trajectory_compressor.py` with lightweight stubs for its optional UI/provider
imports, injects a fake `//4` tokenizer and fake OpenAI-compatible client, and runs the same
trajectory through `hermes eval trajectory-compress --summary-fixture`. Compares output turns,
metrics, notices, and failure/skip behavior without any live provider or credentials.

Usage:
    python3 tests/compare_trajectory_compressor.py \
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


def _stub_module(name: str, **attrs) -> types.ModuleType:
    module = types.ModuleType(name)
    for key, value in attrs.items():
        setattr(module, key, value)
    sys.modules[name] = module
    return module


def load_upstream(upstream: Path):
    sys.path.insert(0, str(upstream))
    _stub_module("fire", Fire=lambda *a, **k: None)
    _stub_module("rich")
    _stub_module("rich.progress", Progress=object, SpinnerColumn=object, TextColumn=object,
                 BarColumn=object, TaskProgressColumn=object, TimeElapsedColumn=object,
                 TimeRemainingColumn=object, MofNCompleteColumn=object)
    _stub_module("rich.console", Console=object)
    _stub_module("hermes_yaml", safe_load=lambda text: {}, safe_dump=lambda value, **kw: "")
    hermes_cli = types.ModuleType("hermes_cli")
    hermes_cli.__path__ = [str(upstream / "hermes_cli")]
    sys.modules["hermes_cli"] = hermes_cli
    _stub_module("hermes_cli.env_loader", load_hermes_dotenv=lambda **kw: None)
    _stub_module("hermes_cli._startup_fast", project_root_str=lambda: str(upstream))
    urls_spec = importlib.util.spec_from_file_location("_hermes_upstream_urls", upstream / "utils" / "urls.py")
    urls = importlib.util.module_from_spec(urls_spec)
    urls_spec.loader.exec_module(urls)
    _stub_module("utils", base_url_hostname=urls.base_url_hostname,
                 base_url_host_matches=urls.base_url_host_matches,
                 atomic_json_write=lambda *a, **k: None)
    # Load the real pure compression marker module without the agent package wall.
    marker_spec = importlib.util.spec_from_file_location(
        "agent.compression_marker", upstream / "agent" / "compression_marker.py"
    )
    marker = importlib.util.module_from_spec(marker_spec)
    agent_pkg = types.ModuleType("agent")
    agent_pkg.__path__ = [str(upstream / "agent")]
    sys.modules["agent"] = agent_pkg
    sys.modules["agent.compression_marker"] = marker
    marker_spec.loader.exec_module(marker)
    retry_spec = importlib.util.spec_from_file_location(
        "agent.retry_utils", upstream / "agent" / "retry_utils.py"
    )
    retry = importlib.util.module_from_spec(retry_spec)
    sys.modules["agent.retry_utils"] = retry
    retry_spec.loader.exec_module(retry)

    spec = importlib.util.spec_from_file_location(
        "upstream_trajectory_compressor", upstream / "trajectory_compressor.py"
    )
    module = importlib.util.module_from_spec(spec)
    sys.modules["upstream_trajectory_compressor"] = module
    spec.loader.exec_module(module)
    return module


class _Tokenizer:
    def encode(self, text: str):
        return [0] * (len(text) // 4)


class _Message:
    def __init__(self, content: str):
        self.content = content


class _Choice:
    def __init__(self, content: str):
        self.message = _Message(content)
        self.finish_reason = "stop"


class _Response:
    def __init__(self, content: str):
        self.choices = [_Choice(content)]


class _Completions:
    def __init__(self, content: str):
        self.content = content
        self.kwargs = []

    def create(self, **kwargs):
        self.kwargs.append(kwargs)
        return _Response(self.content)


class _Client:
    def __init__(self, content: str):
        self.completions = _Completions(content)
        self.chat = types.SimpleNamespace(completions=self.completions)


def python_compress(module, config_dict, trajectory, summary_text):
    config = module.CompressionConfig(**config_dict)
    compressor = module.TrajectoryCompressor.__new__(module.TrajectoryCompressor)
    compressor.config = config
    compressor.tokenizer = _Tokenizer()
    compressor._use_call_llm = False
    compressor.client = _Client(summary_text)
    compressor.logger = types.SimpleNamespace(warning=lambda *a, **k: None, error=lambda *a, **k: None)
    compressed, metrics = compressor.compress_trajectory(trajectory)
    return {"trajectory": compressed, "metrics": metrics.to_dict()}, compressor.client.completions.kwargs


def rust_compress(binary: Path, work: Path, config_dict, trajectory, summary_text):
    config_path = work / "compression.yaml"
    config_path.write_text(
        "\n".join(
            [
                "compression:",
                f"  target_max_tokens: {config_dict['target_max_tokens']}",
                f"  summary_target_tokens: {config_dict['summary_target_tokens']}",
                "protected_turns:",
                f"  first_system: {str(config_dict['protect_first_system']).lower()}",
                f"  first_human: {str(config_dict['protect_first_human']).lower()}",
                f"  first_gpt: {str(config_dict['protect_first_gpt']).lower()}",
                f"  first_tool: {str(config_dict['protect_first_tool']).lower()}",
                f"  last_n_turns: {config_dict['protect_last_n_turns']}",
                "output:",
                f"  add_summary_notice: {str(config_dict['add_summary_notice']).lower()}",
                "  output_suffix: _out",
                "metrics:",
                "  enabled: true",
                "  per_trajectory: true",
                "  output_file: compression_metrics.json",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    fixture = work / "summary.txt"
    fixture.write_text(summary_text, encoding="utf-8")
    input_path = work / "input.jsonl"
    input_path.write_text(json.dumps({"conversations": trajectory}) + "\n", encoding="utf-8")
    output_path = work / "compressed.jsonl"
    state = work / "state"
    home = work / "home"
    state.mkdir(exist_ok=True)
    home.mkdir(exist_ok=True)
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home))
    env.pop("HERMES_MANAGED", None)
    env.pop("HERMES_MANAGED_DIR", None)
    result = subprocess.run(
        [
            str(binary), "--state-dir", str(state), "eval", "trajectory-compress",
            "--input", str(input_path),
            "--output", str(output_path),
            "--config", str(config_path),
            "--summary-fixture", str(fixture),
        ],
        env=env,
        capture_output=True, text=True, check=False,
    )
    if result.returncode != 0:
        raise AssertionError(f"rust trajectory-compress failed ({result.returncode}): {result.stdout}\n{result.stderr}")
    rows = [json.loads(line) for line in output_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert len(rows) == 1
    entry = rows[0]
    metrics = entry.get("compression_metrics")
    aggregate = None
    metrics_path = work / "compressed_metrics.json"
    if metrics_path.exists():
        aggregate = json.loads(metrics_path.read_text(encoding="utf-8"))
    return {"trajectory": entry["conversations"], "metrics": metrics, "aggregate": aggregate}, output_path


def compare_case(module, binary: Path, name: str, config_dict, trajectory, summary_text):
    with tempfile.TemporaryDirectory(prefix="hermes-trajectory-diff-") as temporary:
        work = Path(temporary)
        py, py_kwargs = python_compress(module, config_dict, trajectory, summary_text)
        rs, output_path = rust_compress(binary, work, config_dict, trajectory, summary_text)
        assert py["trajectory"] == rs["trajectory"], (
            f"{name}: compressed trajectories differ\n"
            f"Python: {json.dumps(py['trajectory'], indent=1)[:2000]}\n"
            f"Rust:   {json.dumps(rs['trajectory'], indent=1)[:2000]}"
        )
        if not py["metrics"]["was_compressed"]:
            assert rs["metrics"] is None, f"{name}: uncompressed row unexpectedly carries compression_metrics"
            assert rs["aggregate"]["summary"]["trajectories_skipped_under_target"] == 1
            assert rs["aggregate"]["summary"]["trajectories_compressed"] == 0
            print(f"PASS {name}: turns={len(rs['trajectory'])} compressed=False")
            return
        assert rs["metrics"] is not None
        for key in (
            "original_tokens", "compressed_tokens", "tokens_saved", "original_turns",
            "compressed_turns", "turns_removed", "was_compressed", "still_over_limit",
            "skipped_under_target", "summarization_api_calls", "summarization_errors",
        ):
            assert py["metrics"][key] == rs["metrics"][key], (
                f"{name}: metric {key} Python {py['metrics'][key]!r} != Rust {rs['metrics'][key]!r}"
            )
        assert py["metrics"]["compression_region"] == rs["metrics"]["compression_region"], (
            f"{name}: compression region differs: {py['metrics']['compression_region']} != {rs['metrics']['compression_region']}"
        )
        assert abs(py["metrics"]["compression_ratio"] - rs["metrics"]["compression_ratio"]) < 1e-4
        if py["metrics"]["was_compressed"]:
            assert py_kwargs and py_kwargs[0]["model"] == "google/gemini-3-flash-preview"
            assert py_kwargs[0]["max_tokens"] == config_dict["summary_target_tokens"] * 2
        print(f"PASS {name}: turns={len(rs['trajectory'])} compressed={rs['metrics']['was_compressed']}")


def trajectory(size: int, count: int):
    turns = [
        {"from": "system", "value": "system prompt"},
        {"from": "human", "value": "h" * size},
        {"from": "gpt", "value": "g" * size},
        {"from": "tool", "value": "t" * size},
    ]
    for index in range(count):
        turns.append({"from": "gpt", "value": f"turn {index} " + "x" * size})
        turns.append({"from": "tool", "value": f"tool {index} " + "y" * size})
    turns.append({"from": "gpt", "value": "final answer"})
    turns.append({"from": "human", "value": "thanks"})
    return turns


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    module = load_upstream(args.upstream)
    base = dict(
        tokenizer_name="moonshotai/Kimi-K2-Thinking",
        trust_remote_code=True,
        target_max_tokens=120,
        summary_target_tokens=10,
        protect_first_system=True,
        protect_first_human=True,
        protect_first_gpt=True,
        protect_first_tool=True,
        protect_last_n_turns=2,
        summarization_model="google/gemini-3-flash-preview",
        base_url=module.OPENROUTER_BASE_URL,
        api_key_env="OPENROUTER_API_KEY",
        temperature=0.3,
        max_retries=1,
        retry_delay=0,
        add_summary_notice=True,
        summary_notice_text=module.CompressionConfig().summary_notice_text,
        output_suffix="_out",
        num_workers=1,
        max_concurrent_requests=1,
        skip_under_target=True,
        save_over_limit=True,
        metrics_enabled=True,
        metrics_per_trajectory=True,
        metrics_output_file="compression_metrics.json",
    )
    compare_case(module, args.rust_binary, "over-target compression", base, trajectory(140, 5), "fixture summary text")
    under = dict(base, target_max_tokens=10_000)
    compare_case(module, args.rust_binary, "under-target skip", under, trajectory(20, 2), "unused")
    disabled_notice = dict(base, add_summary_notice=False)
    compare_case(module, args.rust_binary, "no summary notice", disabled_notice, trajectory(140, 5), "fixture summary text")
    print("PASS trajectory_compressor differential cases")


if __name__ == "__main__":
    main()
