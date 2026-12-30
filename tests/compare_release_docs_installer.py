"""Deterministic differential checks for docs/release metadata and installer helpers.

* `release installer-manifest` vs running the pinned `scripts/install.sh --manifest` with bash.
* `release docs-index` vs running the pinned `website/scripts/generate-llms-txt.py` in a
  temporary website layout containing the same docs fixtures.
* `release docs-links` check/fix vs the pinned `website/scripts/check_doc_links.py` in the same
  temporary layout.

No network, credentials or platform-specific tools beyond bash/python3 are required.

Usage:
    python3 tests/compare_release_docs_installer.py \
        --upstream ~/tmp/hermes-agent-upstream --rust-binary target/debug/hermes
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


def run(cmd, cwd=None):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, check=False)


def write_doc(root: Path, relative: str, content: str):
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    args = parser.parse_args()
    state_home = tempfile.TemporaryDirectory(prefix="hermes-release-state-")
    state = Path(state_home.name) / "state"
    home = Path(state_home.name) / "home"
    state.mkdir()
    home.mkdir()
    env = dict(os.environ, HOME=str(home), USERPROFILE=str(home))
    env.pop("HERMES_MANAGED", None)
    env.pop("HERMES_MANAGED_DIR", None)

    def rust_run(arguments, cwd=None):
        return subprocess.run(
            [str(args.rust_binary), "--state-dir", str(state), *arguments],
            cwd=cwd, env=env, capture_output=True, text=True, check=False,
        )

    # 1. Installer manifest exact output parity (both desktop variants).
    for include_desktop in (False, True):
        py = run(["bash", str(args.upstream / "scripts" / "install.sh"), "--manifest"]
                 + (["--include-desktop"] if include_desktop else []))
        assert py.returncode == 0, py.stderr
        rs = rust_run(["release", "installer-manifest"]
                      + (["--include-desktop"] if include_desktop else []))
        assert rs.returncode == 0, rs.stderr
        assert py.stdout.strip() == rs.stdout.strip(), (
            f"installer manifest (desktop={include_desktop}) differs:\n"
            f"Python: {py.stdout!r}\nRust:   {rs.stdout!r}"
        )
        parsed = json.loads(rs.stdout)
        assert parsed["protocol_version"] == 1
    print("PASS installer manifest parity")

    with tempfile.TemporaryDirectory(prefix="hermes-docs-diff-") as temporary:
        work = Path(temporary)
        website = work / "website"
        docs = website / "docs"
        scripts = website / "scripts"
        scripts.mkdir(parents=True)
        shutil.copy2(args.upstream / "website" / "scripts" / "generate-llms-txt.py", scripts / "generate-llms-txt.py")
        shutil.copy2(args.upstream / "website" / "scripts" / "check_doc_links.py", scripts / "check_doc_links.py")
        write_doc(
            docs,
            "getting-started/installation.md",
            "---\ntitle: Installation\ndescription: Install Hermes\n---\n# Installation\nBody.\n",
        )
        write_doc(
            docs,
            "uncurated/topic.mdx",
            "import Tabs from '@theme/Tabs';\n# Uncurated Topic\nSome prose.\n",
        )
        write_doc(
            docs,
            "user-guide/skills/bundled/foo.md",
            "# Skill Page\nShould be excluded from the index.\n",
        )
        write_doc(docs, "index.mdx", "---\ntitle: Home\n---\n# Home\n")
        write_doc(docs, "guides/start.md", "See [install](../getting-started/installation.md).\n")

        # 2. llms.txt + llms-full.txt parity.
        py = run(["python3", "scripts/generate-llms-txt.py"], cwd=website)
        assert py.returncode == 0, py.stderr
        py_index = (website / "static" / "llms.txt").read_text(encoding="utf-8")
        py_full = (website / "static" / "llms-full.txt").read_text(encoding="utf-8")
        rs_dir = work / "rust-static"
        rs = rust_run([
            "release", "docs-index",
            "--docs-dir", str(docs),
            "--output-dir", str(rs_dir),
            "--site-base", "https://hermes-agent.nousresearch.com/docs",
            "--source-prefix", "website/docs",
        ])
        assert rs.returncode == 0, rs.stderr
        rs_index = (rs_dir / "llms.txt").read_text(encoding="utf-8")
        rs_full = (rs_dir / "llms-full.txt").read_text(encoding="utf-8")
        assert py_index == rs_index, (
            "llms.txt differs:\nPython:\n" + py_index + "\nRust:\n" + rs_index
        )
        assert py_full == rs_full, (
            "llms-full.txt differs:\nPython:\n" + py_full + "\nRust:\n" + rs_full
        )
        print("PASS llms.txt and llms-full.txt parity")

        # 3. Route-style doc link check parity (separate copies for the fix passes).
        docs_rs = work / "website_rs" / "docs"
        shutil.copytree(docs, docs_rs)
        write_doc(docs, "guides/route.md", "See [bad](/docs/getting-started/installation#anchor).\n")
        write_doc(docs_rs, "guides/route.md", "See [bad](/docs/getting-started/installation#anchor).\n")
        py_check = run(["python3", "scripts/check_doc_links.py", "--en-only"], cwd=website)
        rs_check = rust_run(["release", "docs-links", "--docs-dir", str(docs_rs)])
        assert py_check.returncode == rs_check.returncode == 1, (py_check.stdout, py_check.stderr, rs_check.stderr)
        assert "Route-style links found" in py_check.stderr
        assert "Route-style links found" in rs_check.stderr
        assert "guides/route.md:1: /docs/getting-started/installation#anchor" in py_check.stderr
        assert "guides/route.md:1: /docs/getting-started/installation#anchor" in rs_check.stderr
        py_fix = run(["python3", "scripts/check_doc_links.py", "--en-only", "--fix"], cwd=website)
        rs_fix = rust_run(["release", "docs-links", "--docs-dir", str(docs_rs), "--fix"])
        assert py_fix.returncode == rs_fix.returncode == 0, (py_fix.stdout, py_fix.stderr, rs_fix.stdout, rs_fix.stderr)
        py_text = (docs / "guides" / "route.md").read_text(encoding="utf-8")
        rs_text = (docs_rs / "guides" / "route.md").read_text(encoding="utf-8")
        assert py_text == rs_text, f"fixed doc differs:\n{py_text}\n---\n{rs_text}"
        assert "[bad](../getting-started/installation.md#anchor)" in py_text, py_text
        assert "Rewrote 1 route-style links in 1 files." in py_fix.stdout
        assert "Rewrote 1 route-style links in 1 files." in rs_fix.stdout
        rs_clean = rust_run(["release", "docs-links", "--docs-dir", str(docs_rs)])
        assert rs_clean.returncode == 0, rs_clean.stderr
        assert "OK: no route-style links" in rs_clean.stdout
        print("PASS doc link check/fix parity")
    state_home.cleanup()
    print("PASS release docs/installer differential cases")


if __name__ == "__main__":
    main()
