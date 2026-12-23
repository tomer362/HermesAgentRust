# Project Instructions

## Build, Target, and Disk Hygiene (All Projects and Subagents)

Build and cache directories (for example Rust `target/`, `node_modules/`, `.venv/`, `dist/`, `build/`, and tool caches) are temporary working state and must not be allowed to fill the disk or the system temp folder.

- Keep build artifacts bounded. Do not let parallel subagents or worktrees accumulate duplicate build output, stale `incremental/` data, per-worktree compiled binaries, or hashed package build directories. Reuse a build cache only when safe; otherwise use an isolated build directory and remove it after the task.
- Before large builds or test runs, check free disk space. After builds, clean stale or duplicate artifacts created by the task or its worktrees, especially merged/completed subagent worktrees. Never delete source files, user data, or shared caches still in use by another active process.
- Do not dump large build outputs in the repository root, home directory, or generic system temp paths. Use the designated approved temp directory if needed and clean it up when done.
- Subagents must leave their worktree and build artifacts tidy: commit or report source changes, remove throwaway outputs, caches, and temporary files they created, and avoid holding build directories open after completion.
- In multi-agent or parallel workflows, serialize builds that share one build directory when required to avoid races, or give each active worktree an isolated target directory; never let completed or idle agents retain large target directories.
- If disk space becomes low, stop spawning heavy builds, identify the largest stale artifacts, clean the safe temporary/build outputs, verify free space recovered, and report what was cleaned before continuing.

## Source Tree and File Structure Hygiene (All Projects and Subagents)

Keep the repository tree intentionally organized. Every file and directory must have a clear purpose, a natural home, and a consistent name.

- Follow the project's existing crate/module/folder conventions before adding anything new. Put code with the feature it belongs to; do not dump unrelated modules or helpers into a central crate/file just because it is convenient.
- Do not leave scratch files, temporary notes, `tmp*`, `*.bak`, `*_old`, debug scripts, throwaway reports, or generated artifacts in the source tree. Remove them before committing.
- Do not add ad-hoc files in the repository root unless the project explicitly uses root files for that purpose. Put feature docs under `docs/` (for example `docs/parity/`) or a crate-local notes/gaps file, tests under `crates/*/tests` or module test modules, and fixtures under the existing fixtures directory.
- Every added file must be referenced by code, configuration, tests, or documentation. No dead modules, duplicate implementations, orphaned fixtures, unused assets, empty directories, or dangling config entries.
- Keep related files grouped and named consistently. When a module grows to mix distinct concerns, split it along clear domain boundaries rather than creating a grab-bag file.
- When moving, renaming, or removing files, update all module declarations, imports, paths, docs, and tests in the same change, and verify the project still builds and tests.
- Prefer extending an existing file organically when that is simpler than creating a new near-duplicate file; conversely, do not stuff an unrelated subsystem into a huge existing file.
- Subagents must report any new directories, files, moves, or deletions in their handoff so integration review can verify the tree stays clean.
