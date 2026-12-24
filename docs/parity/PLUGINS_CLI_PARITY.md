# Plugins CLI depth parity notes

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678`. This slice extends the bounded plugin CLI and
package-manager surface while preserving the existing plugin list/show/enable/disable/config/
capabilities/validate/idle-tasks/pack-show/pack-export behavior and the plugin host security model
(`crates/tools/src/plugins/*`).

## Implemented commands

- `hermes plugins install <identifier>` — local directory, local `.zip` archive, curated catalog
  name, Git URL or `owner/repo[/subdir]` shorthand, `#subdir`, GitHub browser URLs, `--ref` exact
  40-hex commit pins, `--force`, `--allow-removed`, `--enable`/`--no-enable`, `--no-deps`
  (dependency installation is still an explicit gap; `--yes-deps` remains refused).
- `hermes plugins update [name]` — local source refresh, archive refresh, Git autostash
  `git pull --ff-only`, catalog re-pin to the reviewed SHA (including annotated-tag pin peeling),
  feed updates (`artifacts.git` commit or `artifacts.bundle` ZIP with mandatory SHA-256 digest and
  version check), surface-widening consent gate, user-file carrying, tracked-edit backup under
  `plugins-backup/`, publish rollback, and `update` without a name (`--yes` for non-interactive;
  interactive confirmation on a TTY; per-plugin failures continue and exit non-zero).
- `hermes plugins check-updates` / `check [--json]` — read-only provenance/update probe across
  catalog installs, pinned/unpinned Git installs, saved `update_url` feeds (git SHA and semantic
  version like-for-like comparison), `git ls-remote`, local/archive/drift/manual/self-cloned rows
  and pip entry-point rows (PyPI probe remains a gap and reports unknown).
- `hermes plugins adopt <name>` — adopts a self-cloned Git checkout by reading its origin URL and
  HEAD into `.install-metadata.json`; refuses manual/drift/already-provenanced dirs.
- `hermes plugins trust-update-url <name>` — the only path that moves a saved `update_url` tag;
  validates https, reports old → new, and refuses unapproved plaintext/file URLs.
- `hermes plugins doctor [target] [--ci]` — resolves explicit paths, single-plugin categories or
  installed plugin ids; runs manifest/v2/hook/builtin-tool/dependency/update_url/permission/scan
  checks, reports `Plugin Doctor:` findings and exits non-zero under `--ci` on errors.
- `hermes plugins validate` — extended admission checks (manifest_version, python_runtime,
  python dependency declarations, update_url, platforms, requires_plugins, provides_tools built-in
  collisions, provides_hooks validity, bounded static security scan). Python capability probing
  remains a gap.
- `hermes plugins search [term] [--json]`, `browse`, `info` — local `plugin-catalog/*.yaml`
  directory and live JSON catalog (`entries` + `removed`), catalog validation, `removed.yaml`
  union, platform and `requires_hermes` gates.
- `hermes plugins pack show|install|export` — pack parsing/validation (exact 40-hex refs,
  recursive secret/reserved-key rejection, skills, config seeds), catalog resolution for bare
  names, review screen, interactive confirmation or explicit `--yes`, pinned fan-out installs,
  per-plugin enabling/config seeding, partial-failure exit code, and export.

## Deterministic seams (no real network in tests)

- **Catalog**: `HERMES_PLUGIN_CATALOG_DIR` (local YAML directory) and
  `HERMES_PLUGIN_CATALOG_URL` (https, file/local path, or loopback HTTP with the test seam).
  Live JSON payload shape: `{"entries": [...], "removed": [...]}`; invalid entries are skipped
  with warnings and fallback to the local directory.
- **Git process**: `HERMES_PLUGIN_GIT` overrides the git executable (tests use a wrapper script
  or failing script). Local `file://` git repositories exercise the real clone/checkout/pull/
  ls-remote command shapes without network access. Remote `owner/repo` resolves to
  `https://github.com/<owner>/<repo>.git`.
- **Archives**: local `.zip` install/update; feed bundle archives are decoded with bounded
  member count/size, traversal and `.git` metadata rejection; `HERMES_PLUGIN_ARCHIVE_DIR` maps an
  archive URL's basename to a local file.
- **Downloads**: `HERMES_PLUGIN_DOWNLOAD_MAP` points at a JSON object mapping URLs to local files;
  `HERMES_PLUGIN_ALLOW_INSECURE_HTTP=1` explicitly permits plaintext loopback HTTP for local
  loopback tests (default policy is https-only, with redirect scheme validation).
- **Rollback test seam**: `HERMES_PLUGIN_TEST_FAIL_PUBLISH=1` injects a deterministic publish
  failure after the backup move so restore-old-tree behavior is testable.
- **Version axis**: `HERMES_VERSION` overrides the running version used for `requires_hermes` /
  `min_hermes` gating (defaults to the crate version).

## Deterministic tests

Run with the shared target directory (touch sources first as required):

```sh
find crates -name '*.rs' -exec touch {} +
CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=/Users/rachelbernadsky/tmp/HermesAgentRust/target \
  cargo test -p hermes-cli \
  --test plugins_cli --test plugins_cli_depth --test command_parity
```

- `crates/cli/tests/plugins_cli.rs`: existing list/show/config/capabilities/auto-update/remove/
  idle-tasks/validate/pack tests plus local install/update/catalog search and updated
  update-all/catalog-missing expectations.
- `crates/cli/tests/plugins_cli_depth.rs`: loopback live catalog + kill list + validate/doctor,
  local real-git install/pin/pull/update, local ZIP install/update/corrupt rollback, fake git
  process credential scrubbing, catalog re-pin + widening consent refusal + injected publish
  rollback + requires_hermes/platform gates, feed git/semantic/bundle updates + digest mismatch
  rollback + trust-update-url + loopback mutable feed + adopt + update-all plan/--yes, pack
  show/install/config seeding/partial failure.

## Known gaps / parity notes

- In-process Python plugins, bundled plugin loading, Python dependency installation/admission
  (`pm/*`), capability consent UI, and the full upstream security scanner pattern engine remain
  out of scope; the native installer uses a bounded static scanner and refuses dangerous verdicts
  (and non-interactive caution verdicts unless `--force`/reviewed catalog pin).
- `plugins doctor` is static: it does not stage a temporary home, execute `register(ctx)` in a
  subprocess, block sockets at runtime, or report registered tools/hooks/providers; it reports
  `registrations: 0` and states the probe gap. `kind: model-provider` runtime registration probe
  is not ported.
- `plugins validate` does not run the subprocess capability probe, OAuth admission, core-override
  mutation scan, private-import audit, desktop surface/locale pack checks or isolation audit.
- Catalog live fetch has no disk cache, TTL, failure backoff, or in-tree/live newer-pin merge; the
  environment seam supplies the full live JSON document and removals are unioned with local
  `removed.yaml`.
- Git clones are full clones (no shallow/sparse/partial blobless clone), no credential helper
  fallback (embedded URL credentials are scrubbed from recorded source and error text), and no
  foreign-checkout lock files; timeouts use a bounded command wait but `plugins.clone_timeout_seconds`
  is not yet wired into the clone runner.
- Feed `artifacts.bundle` is a native extension of the upstream feed shape; upstream applies git
  feeds only. `min_hermes` checks are enforced on updates, while feed `notes_url` is parsed but
  not displayed.
- Update surface consent prompts only when stdin/stdout are TTYs; non-interactive widening fails
  closed. `update all` does not implement the gateway cadence/auto-apply tick, receipts,
  `/plugins update` slash integration, or per-plugin updater locks.
- Pack install adds an explicit `--yes` extension for deterministic automation; interactive
  review remains mandatory without it. Pack skill ids are displayed, never auto-installed.
- Entry-point (`pip`) plugins are listed/removed as pip-managed and check-updates reports unknown
  because the PyPI probe is not ported.
