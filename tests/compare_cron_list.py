"""Compare read-only Rust cron listing fields with pinned Python Hermes."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from compare_scripted_turn import UPSTREAM, check_equal

REFERENCE = r'''
import json
from cron.jobs import list_jobs, effective_job_state
jobs = []
for job in list_jobs(include_disabled=True):
    enabled = job.get("enabled", True)
    state = effective_job_state(job)
    if enabled or state == "paused":
        schedule = job.get("schedule_display") or "?"
        jobs.append({
            "id": job.get("id", "unknown"),
            "state": state,
            "enabled": enabled,
            "name": job.get("name", ""),
            "schedule": schedule,
            "next_run_at": job.get("next_run_at") or "?",
        })
print(json.dumps(jobs, sort_keys=True))
'''

FIXTURE = {
    "jobs": [
        {"id": "active", "name": "Active", "enabled": True,
         "schedule": {"expr": "0 9 * * *"}, "next_run_at": "2030-01-01T09:00:00+00:00"},
        {"id": "paused", "name": "Paused", "enabled": False, "state": "paused",
         "schedule": {"value": "every 1h"}, "next_run_at": "2030-01-01T10:00:00+00:00"},
        {"id": "disabled", "name": "Disabled", "enabled": False, "state": "scheduled"},
        {"id": "done", "name": "Done", "enabled": False, "state": "completed"},
        {"id": "stale-pause", "name": "Stale pause", "enabled": True, "state": "paused"},
        {"id": "fallback-name", "prompt": "Fallback label", "enabled": True,
         "schedule_display": "at 2030-01-02", "next_run_at": None},
        {"id": "skill-name", "skills": ["  Skill label  "], "enabled": True},
        {"id": "script-name", "script": "  /opt/check.sh  ", "enabled": True},
        {"id": "Identifier label", "enabled": True},
    ]
}


def run(*args, **kwargs):
    return subprocess.check_output([str(arg) for arg in args], text=True, timeout=30, **kwargs).strip()


FIELDS = ("id", "state", "enabled", "name", "schedule", "next_run_at")


def projection(jobs):
    """The parity fields of the extended `cron list --json` records."""
    return [{field: job[field] for field in FIELDS} for job in jobs]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    binary = args.rust_binary.resolve(strict=True)
    check_equal("upstream HEAD", run("git", "-C", upstream, "rev-parse", "HEAD"), UPSTREAM)

    with TemporaryDirectory(prefix="hermes-cron-list-") as directory:
        root = Path(directory)
        py_home, rust_root = root / "python", root / "rust"
        py_home.mkdir()
        rust_root.mkdir()
        (rust_root / "profiles").mkdir()
        rust_profile = rust_root / "profiles" / "work"
        rust_profile.mkdir()
        (rust_profile / "config.yaml").write_text("{}\n", encoding="utf-8")
        py_profile = py_home / "profiles" / "work"
        (py_profile / "cron").mkdir(parents=True)
        (rust_profile / "cron").mkdir()
        payload = json.dumps(FIXTURE)
        (py_profile / "cron" / "jobs.json").write_text(payload, encoding="utf-8")
        (rust_profile / "cron" / "jobs.json").write_text(payload, encoding="utf-8")
        env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
        env.update(HERMES_HOME=str(py_profile), HOME=str(py_home), USERPROFILE=str(py_home))
        expected = json.loads(run(sys.executable, "-c", REFERENCE, cwd=upstream, env=env))
        actual = projection(json.loads(run(binary, "--state-dir", rust_root, "-p", "work", "cron", "list", "--json")))
        check_equal("default cron list projection", actual, expected)
        expected_all = json.loads(run(sys.executable, "-c", REFERENCE.replace(
            'if enabled or state == "paused":', 'if True:'), cwd=upstream, env=env))
        actual_all = projection(json.loads(run(binary, "--state-dir", rust_root, "-p", "work", "cron", "list", "--all", "--json")))
        check_equal("--all cron list projection", actual_all, expected_all)
        assert not (rust_root / "cron").exists(), "selected-profile listing escaped its profile"
    print("Rust cron list projection agrees with pinned Python fixtures.")


if __name__ == "__main__":
    main()
