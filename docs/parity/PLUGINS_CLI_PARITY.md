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
  (installs disabled), and `--yes-deps` (answers the Python dependency consent question for
  non-interactive installs). Declared Python requirements are admitted and installed through the
  bounded PM (`crates/tools/src/plugins/pm.rs`); a decline, non-interactive refusal, invalid
  declaration or admission refusal leaves the plugin installed but disabled with a clear reason.
- `hermes plugins update [name] [--yes-deps] [--yes-node]` — local source refresh, archive refresh, Git autostash
  `git pull --ff-only`, catalog re-pin to the reviewed SHA (including annotated-tag pin peeling),
  feed updates (`artifacts.git` commit or `artifacts.bundle` ZIP with mandatory SHA-256 digest and
  version check), surface-widening consent gate, user-file carrying, tracked-edit backup under
  `plugins-backup/`, publish rollback, per-plugin updater locks
  (`<profile>/cache/plugin-update-locks/<name>.lock`, busy holder refuses without changing the
  tree), and `update` without a name (`--yes` for non-interactive; interactive confirmation on a
  TTY; per-plugin lock/refusal failures continue and exit non-zero; records check results).
  Python dependencies added by an update pass the same admission/consent gate: `--yes-deps`
  installs new/changed requirements, interactive TTY prompts, and non-interactive updates without
  consent disable the plugin with a warning instead of leaving it broken. `--yes-node` (or an
  interactive TTY prompt) refreshes a plugin-local Node sidecar (`package.json`) after the update;
  non-interactive updates without consent warn and leave the Python path untouched.
  `plugin_surface` tracks effective pyproject/manifest Python requirements for widening-surface
  consent. Updating an authored `pyproject.toml` package that changed name or dropped packaging
  uninstalls the stale distribution. `plugins remove` also uninstalls recorded PM requirements
  and the plugin package (best effort).
- Plugin update cadence (`plugin_cadence.rs`): clock-gated check with
  `plugins.auto_update_check_hours` (default 24, 0 disables), `last-run` marker, persisted
  results, `plugin-check` update receipt under `logs/update_receipts/` rotated to 20 entries,
  opt-in `plugins.auto_apply` unattended apply for catalog/git rows only (skips `--ref` holds and
  flags widened pins for review), wired at gateway boot, plus `/plugins update`,
  `/plugins auto-update [on|off]` and the `/plugins` quick-glance slash commands.
- `hermes plugins check-updates` / `check [--json]` — provenance/update probe across catalog
  installs, pinned/unpinned Git installs, saved `update_url` feeds (git SHA and semantic version
  like-for-like comparison), `git ls-remote`, local/archive/drift/manual/self-cloned rows and pip
  entry-point rows probed against the PyPI JSON API by owning distribution (`Name:` metadata, not
  import root). Records per-plugin results with the checked install fingerprint under
  `<profile>/plugin-update-checks/results.json`.
- `hermes plugins adopt <name>` — adopts a self-cloned Git checkout by reading its origin URL and
  HEAD into `.install-metadata.json`; refuses manual/drift/already-provenanced dirs.
- `hermes plugins trust-update-url <name>` — the only path that moves a saved `update_url` tag;
  validates https, reports old → new, and refuses unapproved plaintext/file URLs.
- `hermes plugins doctor [target] [--ci] [--install-deps] [--yes-deps]` — resolves explicit
  paths, single-plugin categories or installed plugin ids, copies the plugin into a throwaway `HERMES_HOME` staging tree, runs the
  subprocess capability probe (sockets blocked, `register(ctx)` or model-provider import-time
  registration), reports manifest/v2/hook/builtin-tool/dependency/update_url/permission/scan
  checks, checks effective Python requirements (`python_dependencies` / `pip_dependencies`, or an
  authored `pyproject.toml` `[project].dependencies`) against the probe interpreter's
  distribution metadata without importing plugin code, runs bounded PM admission policy checks
  (refusing direct URLs/paths/editable specs, warning on unbounded requirements), supports
  `--install-deps`/`--yes-deps` to prepare declared requirements through the PM, reports actual
  registration diffs and hook callback signature errors, `requires_plugins` missing-id/advisory-range warnings and unknown
  `config_schema` type warnings, prints `Plugin Doctor:` findings plus registered tool/hook/provider
  counts and exits non-zero under `--ci` on errors.
- `hermes plugins validate` — admission checks (manifest_version, python_runtime, python
  dependency declarations, update_url, platforms, requires_plugins, provides_tools built-in
  collisions with bundled-platform handover, provides_hooks validity, bounded static security
  scan), the subprocess capability probe comparing declared vs registered tools/hooks/middleware
  (including `providers.register_provider` for `kind: model-provider`), `no core override` static
  audit and private-core-import/attribute warnings. Empty `__init__.py` files skip the probe to
  keep manifest-only fixtures admissible.
- `hermes pm plan|install|update|remove|uninstall|list|admit|verify|status|doctor|gc` — bounded
  Python/Node package manager over `<profile>/pm/venv`, `<profile>/pm/state.json` and
  `<profile>/pm/lock.json` (`crates/cli/src/pm_cmd.rs`). `plan` shows deterministic steps without
  executing (including the `install_plugin_package` step for authored `pyproject.toml` plugin
  packages); `install`/`update`/`remove` (`uninstall` alias) require `--yes` (or interactive TTY
  confirmation); `update` passes pip `--upgrade` and refreshes the deterministic SHA-256
  requirement lock hash; repeated `install` calls merge requirements per owner and explicit
  removes prune only matching specs; `list [--plugin] [--json]` prints recorded owners/requirements
  and hashes; `--offline`/`HERMES_PM_OFFLINE=1`/`plugins.pm.offline: true` disable network
  resolution (`PIP_NO_INDEX=1`, fail-closed when requirements need network); `admit` validates
  requirement policy without running commands; `verify` checks the interpreter's distribution
  metadata through a sentinel probe. Plugins can be targeted with `--plugin <dir|id>` and/or
  explicit `--package <requirement>` specs. Direct URLs, paths, editable/option-shaped specs and
  malformed markers are refused before any subprocess starts; child envs are scrubbed to safe OS
  variables plus isolated pip config/cache and package-manager constants. Every executed plan
  (including gate refusals) writes a schema-1 sync receipt to `<profile>/logs/update_receipts/`
  (`latest.json` plus rotated `pm_*.json`, kept at 20); `pm status` prints it. `pm doctor [--json]`
  checks state/lock parsing, owner requirement hashes, lock/state agreement, invalid specs,
  interpreter availability, environment paths and stale temp files with a failing exit code on
  errors; `pm gc --yes [--json]` removes stale PM/receipt atomic-write temp files. Authored
  `pyproject.toml` plugin packages add `install_plugin_package` (`pip install --no-deps <installed
  plugin dir>`, after requirements and before verification), including package-only plugins with
  no declared dependencies; `plugins install --yes-deps` / `doctor --yes-deps` apply the same
  consent/admission gates. Plugins with a `package.json` get a plugin-local Node sidecar:
  `plugins install --yes-node` (or interactive TTY prompt) runs `npm ci --no-audit --no-fund`
  when a regular `package-lock.json` exists, otherwise `npm install --no-audit --no-fund`, in the
  plugin directory with the scrubbed PM environment and `NPM_CONFIG_CACHE=<profile>/cache/pm/npm`;
  failure warns without blocking the Python path and no ambient credentials cross. Authored
  `pyproject.toml` packages record `plugin_package` in PM state/lock; remove and package-dropping
  update plans include an `uninstall_plugin_package` step. PM/Node child envs forward a validated
  allowlist of mirror settings (`PIP_INDEX_URL`, `PIP_EXTRA_INDEX_URL`, `PIP_TRUSTED_HOST`,
  `PIP_CERT`, `PIP_CLIENT_CERT`, `PIP_PROXY`, `PIP_TIMEOUT`, `PIP_RETRIES`, with `UV_INDEX_URL`
  bridged to pip when unset; `NPM_CONFIG_REGISTRY` for npm) from the ambient env and
  `plugins.pm.index_url`/`extra_index_url`/`trusted_host`/`npm_registry`.
  `plugins.pm.release_age_days` / `HERMES_PM_RELEASE_AGE_DAYS` adds pip
  `--uploaded-prior-to=<now - days>` to install/update resolution commands (1..=3650; 0 disables).

- `hermes plugins search [term] [--json]`, `browse`, `info` — local `plugin-catalog/*.yaml`
  directory and live JSON catalog (`entries` + `removed`) with a disk cache
  (`<profile>/cache/plugin-catalog.json`), 6h success TTL, 24h stale window, 60s failed-fetch
  backoff and newer-pin merge against the in-tree catalog (checkout commit time vs `generated_at`,
  version fallback), catalog validation, `removed.yaml` union, platform and `requires_hermes`
  gates. Catalog entries parse the full upstream display/metadata shape (`image`, `screenshots`,
  `readme`, `title`, `onboarding`, `default`, `known_issues`), validate images/screenshots to
  GitHub hosts, validate `docs_url`, gate `default` to official/verified tiers and `default: ">=X"`
  specs against the running version, and merge curated `onboarding`/`title`/`default` fields from
  the in-tree catalog. HTTP downloads (catalog, feeds, packs, archives) accept gzip responses and
  inflate with a bounded size cap; plaintext redirects still fail closed.
- `hermes plugins pack show|install|export` — pack parsing/validation (exact 40-hex refs,
  recursive secret/reserved-key rejection, skills, config seeds), catalog resolution for bare
  names, review screen, interactive confirmation or explicit `--yes`, pinned fan-out installs,
  per-plugin enabling/config seeding, partial-failure exit code, and export. Export reads the
  authoritative install-metadata `source`/`revision` first (so catalog and monorepo-subdir installs
  with no in-tree `.git` export with their `subdir`), falling back to the checkout's origin/HEAD
  for pre-metadata/self-cloned plugins.

## Deterministic seams (no real network in tests)

- **Catalog**: `HERMES_PLUGIN_CATALOG_DIR` (local YAML directory) and
  `HERMES_PLUGIN_CATALOG_URL` (https, file/local path, or loopback HTTP with the test seam).
  Live JSON payload shape: `{"entries": [...], "removed": [...]}`; invalid entries are skipped
  with warnings and fallback to the local directory. Cache/test seams:
  `HERMES_PLUGIN_CATALOG_NOW` (epoch seconds clock), `HERMES_PLUGIN_CATALOG_TTL_SECONDS`,
  `HERMES_PLUGIN_CATALOG_MAX_STALE_SECONDS` and
  `HERMES_PLUGIN_CATALOG_FAILURE_TTL_SECONDS`; the cache records the source URL so switching
  catalogs in tests refetches instead of serving another URL's snapshot.
- **Capability probe**: `HERMES_PLUGIN_PYTHON` overrides the probe interpreter (tests inject a
  fake process) and `HERMES_PLUGIN_PROBE_TIMEOUT_SECONDS` bounds the wait (default 30s). The
  probe script always blocks `socket.create_connection`/`connect`/`connect_ex`, uses a scratch
  `HERMES_HOME`, records tools/memory tools/hooks/middleware/commands/providers/trusted-inbound,
  and reports hook callback `**kwargs` compatibility.
- **PyPI probe**: `HERMES_PLUGIN_PYPI_BASE` overrides `https://pypi.org` for loopback/fake HTTP
  tests; `HERMES_PLUGIN_DOWNLOAD_MAP` still applies to the exact PyPI URLs.
- **Updater locks**: `HERMES_PLUGIN_UPDATE_LOCK_STALE_SECONDS` bounds stale lock takeover (default
  30 minutes).
- **Git process**: `HERMES_PLUGIN_GIT` overrides the git executable (tests use a wrapper script
  or failing script). Local `file://` git repositories exercise the real clone/checkout/pull/
  ls-remote command shapes without network access. Remote `owner/repo` resolves to
  `https://github.com/<owner>/<repo>.git`. Clones are depth-1 shallow; a subdirectory install uses
  a blobless (`--filter=blob:none`) sparse checkout and exact `--ref` pins fetch only the pinned
  commit. `plugins.clone_timeout_seconds` (default 300, clamped to 3600, invalid values warn and
  fall back) bounds clone/fetch/checkout with the upstream slow-connection hint.
- **Metadata lock**: read-modify-write of `<profile>/plugins/.install-metadata.json` is serialized
  across threads/processes by `<profile>/plugins/.install-metadata.json.lock`;
  `HERMES_PLUGIN_METADATA_LOCK_TIMEOUT_SECONDS` (default 10) and
  `HERMES_PLUGIN_METADATA_LOCK_STALE_SECONDS` (default 60, 0 disables takeover) bound waiting and
  stale-lock reclamation. Each record update re-reads the current sidecar under the lock.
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
- **PM receipts/Node sidecar**: receipts live under `<profile>/logs/update_receipts/` and share
  the updater/plugin-check schema (`schema`, `kind`, `action`, `plugin`, `requirements`, `steps`,
  `outcome`, `exit_code`, `warnings`, `refusal`). `HERMES_PM_NPM` overrides the npm executable for
  the Node sidecar (tests inject a logging fake script); `HERMES_PM_INTERPRETER` injects the PM
  interpreter for package/verify/receipt doctor tests.
- **Bounded PM**: `PmRunner`/`ProcessPmRunner` (injectable fake runner in unit tests),
  `HERMES_PM_INTERPRETER` (interpreter used for pip/verify/uninstall, skipping venv creation),
  `HERMES_PM_PYTHON` (base interpreter for venv creation), `HERMES_PM_TIMEOUT_SECONDS` (default
  300, clamped to 3600), `HERMES_PM_OFFLINE` (`1` disables network resolution) and
  `plugins.pm.offline: true`, `plugins.pm.index_url`/`extra_index_url`/`trusted_host`/
  `npm_registry`, `plugins.pm.release_age_days` and `HERMES_PM_RELEASE_AGE_DAYS` (deterministic
  `PmOptions::with_clock` unit seam). The verification probe prints
  `HERMES_PM_VERIFY_JSON:{"missing":[...],"present":[...]}`; tests inject a fake interpreter
  script that logs argv/env to a temp file and prints this sentinel. PM commands run in their own
  process group and timeouts terminate the group.
- **Plugin host subunit seams**: `plugins.in_process.enabled: true` explicitly requests in-process
  Python and fails closed with an error diagnostic when no embedded backend is linked (the
  `in-process-python` feature is only the backend seam; default discovery-only `in_process`
  behavior is unchanged). `plugins.load_timeout_seconds: 0` and
  `plugins.hook_callback_timeout: 0` disable those deadlines; negative values keep defaults.
- **Gateway platform events and prompt observers**: `Platform::attach_platform_event_handler`
  (Telegram and Discord) and `GatewayRouter::handle_platform_event` (authorized dispatch into the
  profile hook chain) are the seams for `gateway_platform_event`; `PromptHookObserver` on
  `ApprovalRegistry`/`ClarifyRegistry` records `PromptOpened`/`PromptSettled` events and
  `RuntimePromptHookObserver` queues both hook pairs off the prompt path in order.
  `HookedApprovalPrompt`/`HookedClarifyPrompt` wrap CLI interactive and RPC/ACP prompt surfaces
  when a `TurnHooks` chain is attached. Provider credential-pool bindings accept
  `ErrorClassificationHook` (`Binding::with_error_classification_hook`,
  `classify_failure_with_hook`) and `PluginHost` implements the trait over
  `transform_api_error_classification`.
- **Object providers / state / events / facades**: bidirectional worker protocol ops
  `provider_call`, `state_get`, `state_set`, `state_delete`, `state_keys`, `emit_event`,
  `set_config` and `llm_complete`; tests drive real Python plugins in a tempdir and assert
  object-provider descriptors/method calls, built-in collision rejection, durable state files,
  host/worker events, native media registry bridging, plugin config round-trips/locking/fail-closed
  parse, and trust-gated LLM completion/structured parsing via an injected fake backend. The fake worker fixture adds
  `load_delayed`, `hook_delayed`, `load_slow_child` (with pid file) for deterministic timeout and
  process-group cleanup tests.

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
  update-all/catalog-missing expectations; pack export from install metadata (catalog/subdir
  without `.git`) and skipping foreign-harness/staging discovery dirs.
- `crates/cli/tests/plugins_cli_depth.rs`: loopback live catalog + kill list + validate/doctor,
  local real-git install/pin/pull/update, local ZIP install/update/corrupt rollback, fake git
  process credential scrubbing, catalog re-pin + widening consent refusal + injected publish
  rollback + requires_hermes/platform gates, feed git/semantic/bundle updates + digest mismatch
  rollback + trust-update-url + loopback mutable feed + adopt + update-all plan/--yes, pack
  show/install/config seeding/partial failure; gzip live catalog + metadata field/tier
  validation, shallow/sparse fake-git clone args + clone timeout warning, doctor Python
  requirement probe + `pyproject.toml` parsing + manifest-v2 warnings.
- `crates/cli/tests/plugins_pm_depth.rs`: `--yes-deps` install preparing requirements with
  scrubbed env + fake PM interpreter, non-interactive dependency refusal leaving disabled,
  direct-URL admission refusal, `--yes-deps` update admission and non-interactive update
  disabling, doctor admission diagnostics, and `hermes pm` plan/install/remove/admit/verify
  confirmation, offline/network and safe-env gates.
- `crates/runtime/tests/native_hook_fire_sites.rs`: native `pre_api_request`/`post_api_request`/
  `api_request_error` around turn provider attempts (success/failure payloads, route/session
  fields), streaming `on_stream_start`/`on_stream_delta` (text + opt-in reasoning)/
  `on_stream_end` (success/failure) and `on_interim_message`, `pre_approval_request`/
  `post_approval_response` around external approval (denied choice + tool result), `pre_verify`
  continue directives with changed paths/coding/attempts and `agent.max_verify_nudges`-style
  bound, verify-on-stop precedence, and `post_compaction` on a committed compaction.
  `crates/runtime/tests/subagent.rs` covers `subagent_start`/`subagent_stop` metadata and
  redaction-safe payload wiring; `crates/tools/src/speech.rs` unit tests cover
  `pre_transcription` overrides/payload. `crates/runtime/src/native_hooks.rs` unit tests cover directive parsing
  and bounded payload builders; `crates/tools/src/plugins/pm_receipt.rs` unit tests cover receipt
  round-trip/refusal fields and rotation. `crates/tools/src/plugins/pm.rs` unit tests add
  pyproject package install planning/execution, Node sidecar `ci`/`install` selection/scrubbed env/
  consent, and `doctor`/`gc` state-lock-temp integrity checks.
- `crates/cli/tests/plugins_pm_depth.rs` additionally covers PM receipts + `pm status`/`doctor`/
  `gc`, gated refusal receipts, pyproject package-only install consent through the fake PM
  interpreter, Node sidecar consent/`npm ci`/`npm install` through a fake npm executable,
  `plugins update --yes-node` sidecar refresh, `plugins remove` package uninstall, and
  `plugins.pm` mirror/release-age policy forwarding. `crates/tools/src/plugins/pm.rs` unit tests
  also cover plugin-package tracking/uninstall on remove/update, mirror env validation and
  release-age cutoff/args.
- `crates/tools/tests/plugins_host_depth4.rs` also covers dynamic `ctx.register_locale`/
  `register_locale_dir` layers (path containment, broken-file diagnostics) and manifest-only
  `provides_locales` packs; `crates/rpc/src/i18n.rs` unit tests cover merging dynamic host locale
  layers into `i18n.languages`/`i18n.catalog`.
- `crates/tools/tests/plugins_session_env.rs`: plugin session env resolution at spawn for terminal
  foreground commands (set/unset values, per-spawn re-resolution and shell snapshot exclusion) and
  `execute_code` kernel env passthrough/unset.
- `crates/tools/tests/plugins_pm_inprocess.rs`: object-taking provider registrars + method calls +
  built-in collision validation, `ctx.state` host-backed durable JSON, host/worker event round
  trip, explicit in-process Python refusal without executing plugin code, zero-timeout disabled
  load/hook deadlines, and worker process-group descendant reaping on timeout.
- `crates/tools/src/plugins/pm.rs` unit tests: declaration parsing (manifest/pyproject/external),
  requirement policy refusals/markers, admission errors/warnings, deterministic plan/install/
  remove gates with fake runner, offline env/plan, verification missing-report handling and safe
  env scrub. `crates/tools/src/plugins/llm.rs` unit tests cover trust policy defaults,
  independent override gates, allowlist `*`, task ownership and call-shape validation.
- `crates/tools/tests/plugins_facades.rs`: `ctx.set_config`/`ctx.get_config` round trip,
  path/reserved-root refusal, persistence + concurrent locked writes, malformed-config fail-closed,
  `ctx.llm` trust gates/structured output/image data URLs/async siblings/task routing/injected
  backend and unavailable backend, media registry bridging for image/video/TTS/transcription
  providers plus failure/collision handling, and direct `*.dist-info` entry-point loading. `crates/tools/src/plugins/in_process.rs` tests cover the refusal status/message and
  safe in-process env contract.
- `crates/cli/tests/plugins_runtime_depth.rs`: capability probe (declared/undeclared/crashing
  register, socket block, staged doctor home, hook `**kwargs`, model-provider registration),
  fake interpreter process seam and bounded timeout, scanner depth/comment/test/main-guard
  demotions + symlink escape, core-override failure + private-import warnings, catalog cache/TTL/
  backoff/newer-pin merge, PyPI entry-point probe + results fingerprints, opt-in project/entry-
  point discovery, per-plugin lock refusal during update-all, cadence results and `/plugins`
  slash commands.
- `crates/cli/tests/plugin_hooks_runtime.rs`: CLI one-shot turn with an allowlisted shell
  `pre_tool_call` modify hook rewriting `fixture_echo` args via the shared runtime.
- `crates/tools/tests/plugins_hooks_lifecycle.rs`: real external plugin host pre/post tool and
  `pre_llm_call` hooks across native `run_turn` (modify/block/context/order) plus shell hook
  modify/block/context and allowlist gating; `transform_api_error_classification` through
  `PluginHost` into `hermes_providers::pool::classify_failure_with_hook`; `crates/providers/src/pool/tests.rs`
  covers binding hook override/invalid-fallthrough; `crates/tools/src/prompt_hooks.rs` covers
  human-input wrapper payloads/order/redaction; `crates/gateway/src/approval.rs` and `clarify.rs`
  unit tests cover registry observer open/settle/timeout/cancel and coalesced prompt semantics;
  `crates/gateway/src/prompt_hooks.rs` covers ordered redacted observer dispatch;
  `crates/gateway/src/router/plugin_hooks_tests.rs` covers authorized `gateway_platform_event`
  dispatch; `crates/gateway/src/discord/tests.rs` and `telegram/tests.rs` cover platform-event
  normalization and adapter hook envelopes.
- `crates/tools/tests/plugins_host.rs`: manifest `platforms` runtime gating, `default_platforms`
  toolset scoping and `attach_profile_plugins` skills/tools filtering.
- `crates/gateway/src/router/plugin_hooks_tests.rs`,
  `crates/gateway/src/api_server/plugin_hooks_tests.rs` and
  `crates/rpc/tests/plugin_lifecycle.rs`: gateway pre-dispatch rewrite/skip, post-admission
  handled reply, `pre_command`/session reset/finalize payloads, plugin+shell hook ordering and
  RPC session/command lifecycle hooks plus `accept_hooks`.
- `crates/tools/tests/plugins_host.rs` additionally covers skipped foreign-harness/staging/dunder dirs and project-over-user discovery precedence.
- `crates/tools/tests/plugins_host_depth4.rs`: CLI command registration/execution, automation
  blueprint validation/namespacing, session env registration/resolution and callable system
  prompt sections with session info; portable `plugin.json` skill + `mcp.json` stdio/remote
  adaptation without a worker (containment/unsafe server rejection); closed-schema tool argument
  refusal, `max_result_size_chars` truncation and static/callable `deadline_floor` metadata;
  `requires_hermes` host gate. `crates/tools/tests/plugins_hooks_lifecycle.rs` adds native
  `transform_llm_output` / terminal `transform_terminal_output` wiring; `shell_hooks.rs` unit
  tests cover persisted `--accept-hooks` consent and live config/allowlist resync.

## Known gaps / parity notes

- In-process Python plugins: default `in_process` remains discovery-only and an explicit
  `plugins.in_process.enabled: true` fails closed with an error diagnostic (no Rust Python
  embedding backend linked). Bundled plugin loading, capability consent UI, and the full upstream
  security scanner pattern engine remain out of scope; the native installer uses a bounded static
  scanner (structural checks + curated dangerous/caution patterns with comment/doc/test/
  main-guard/locale context demotions) and refuses dangerous verdicts (non-interactive caution
  verdicts unless `--force`/reviewed catalog pin). The scanner does not reproduce every context
  heuristic in `plugins_install_scan_context.py`.
- Bounded PM: plugin Python dependency admission/installation is pip-based into
  `<profile>/pm/venv` with profile-local state; authored `pyproject.toml` plugin packages install
  and uninstall with `pip install --no-deps <plugin dir>` / `pip uninstall -y <name>` tracked in
  state/lock, Node sidecars run consent-gated `npm ci`/`npm install` and refresh on
  `plugins update --yes-node`, PM sync receipts + `pm status`/`doctor`/`gc` are implemented, and
  validated PyPI/npm mirror forwarding plus the bounded pip release-age policy
  (`plugins.pm.release_age_days`) are enforced. Upstream uv workspace members/generation
  environments, core `uv.lock` closure sync, plugin eviction/rollback generations and PM
  bundle/env/repair/lock commands remain gaps. The external worker uses the PM venv interpreter
  when it exists, but a running process needs a restart before newly installed distributions
  become importable.
- `plugins doctor` runs the staged subprocess probe and checks Python dependency satisfaction
  against the runtime interpreter's metadata plus bounded admission policy; `--install-deps`/
  `--yes-deps` prepare dependencies through the PM (non-interactive requires `--yes-deps`). Full
  upstream desktop/locale/OAuth admission checks remain gaps. `plugins validate` runs
  core-override and private-import static audits as a bounded line/scope analyzer (not a full
  Python AST); it does not run OAuth admission, desktop surface/locale pack checks or the
  isolation audit.
- Catalog live fetch has a disk cache/TTL/stale window/failure backoff, newer-pin merge and bounded
  gzip support, but still has no default remote URL (configured by `HERMES_PLUGIN_CATALOG_URL`).
- Git clones are shallow depth-1 (blobless + sparse checkout for subdirs), no credential helper
  fallback (embedded URL credentials are scrubbed from recorded source and error text);
  `plugins.clone_timeout_seconds` bounds clone/fetch/checkout with clamping and invalid-value
  warnings.
- Feed `artifacts.bundle` is a native extension of the upstream feed shape; upstream applies git
  feeds only. `min_hermes` checks are enforced on updates, while feed `notes_url` is parsed but
  not displayed.
- Update surface consent prompts only when stdin/stdout are TTYs; non-interactive widening fails
  closed. The cadence check runs at gateway boot and the scheduled-check seam is clock-gated;
  a long-lived gateway periodic housekeeping loop is not wired, and `plugins.auto_apply` applies
  through the same lock/surface/scan gates as named updates (catalog pins accept a caution scan,
  widened pins become `needs_review`).
- Pack install adds an explicit `--yes` extension for deterministic automation; interactive
  review remains mandatory without it. Pack skill ids are displayed, never auto-installed.
- Entry-point (`pip`) plugins are listed/removed as pip-managed; check-updates probes the PyPI
  JSON API by owning distribution metadata and reports unknown when offline/not on PyPI.
- Project plugins are discovered/listed when `HERMES_ENABLE_PROJECT_PLUGINS=1` (project wins on
  key collision); entry-point imports still run only in the external worker under
  `plugins.isolation: host`.
- **Shell hooks** (`crates/tools/src/plugins/shell_hooks.rs`, shared with `cli/src/hooks_cmd.rs`):
  `hooks:` config parsing/allowlist consent (`HERMES_ACCEPT_HOOKS`, `hooks_auto_accept`,
  `HERMES_SAFE_MODE`), bounded subprocess execution with JSON stdin and Hermes/Claude-Code wire
  response parsing (block/modify/approve/context, exit-2 `pre_tool_call` blocks, `fail_closed`),
  fullmatch tool matchers, and runtime `TurnHooks` integration in CLI/gateway/RPC/ACP turns plus
  gateway/RPC lifecycle hooks. Shell hooks run in their own Unix process group and timeout
  cleanup now SIGTERM/SIGKILLs the group (Windows uses `taskkill /T /F`). Live config/allowlist
  re-sync runs lazily on invocation at the upstream 30-second cadence (adds/removes/revokes apply
  without restart, malformed config/allowlist adds but never disarms), and `--accept-hooks` /
  env / `hooks_auto_accept` consent is persisted atomically to `shell-hooks-allowlist.json`
  under a cross-process lock. There is no dedicated gateway housekeeping loop, so a revoked hook
  stops at the next hook invocation (/ gateway session open where the host opens a session).
- **Plugin lifecycle and host depth** (`crates/tools/src/plugins/runtime.rs`): shared
  `ProfileHookRuntime` composes plugin host then shell hooks; manifest `platforms` runtime gating
  with `win32`/`darwin` aliases and skip diagnostics; `register_tool(default_platforms=...)`
  captured and platform-filtered (`plugin_tools_for_platform`, `attach_profile_plugins`); plugin
  skills attached for gateway/RPC/ACP turns; gateway messaging hooks (`pre_gateway_dispatch`
  skip/rewrite, `post_gateway_admission` handled/reply, `pre_command`, `on_session_reset`,
  `on_session_finalize`, `agent_loop_stopped`); RPC hooks (`on_session_open`, `pre_command`,
  `on_session_finalize` messages on `session.close`, `on_session_delete`,
  `agent_loop_stopped`); ACP lifecycle hooks (`on_session_open` on new/load/resume/fork,
  `pre_command` for local slash commands, `on_session_finalize` on disconnect) via
  `AcpRunner::invoke_hook`/`ProfileTurnRunner`; `hermes acp --accept-hooks` propagated through
  `ProfileTurnRunner` into `ProfileBackend`. Object-taking provider registrars stay as validated
  descriptors in `object_provider_registrations()`, can be called via `call_object_provider()`,
  and media providers bridge into the native `MediaProviderRegistry` through
  `PluginHost::register_media_providers`; wiring web/browser/secret/memory/delegation native
  registries (synchronous/closed-enum adapters), session RPC, callable references and remote
  facades remain gaps. `ctx.set_config` persists plugin-relative settings under the profile config
  lock and `ctx.llm` routes through the host trust gate with an injectable
  `PluginLlmBackend`. Depth slice 4 adds: shell-hook live resync/persisted consent; native
  `transform_llm_output`/`transform_terminal_output` wiring and `pre_verify` host helper;
  auxiliary-call hook bridge for CLI interactive and RPC auxiliary clients; CLI command
  registration/execution, validated automation blueprints, session env resolution and callable
  system prompt sections with session info; portable `plugin.json` skills/MCP adaptation without
  the worker; `requires_hermes` runtime gating; `max_result_size_chars`/`deadline_floor` tool
  metadata; and `plugins show` isolation `Runs in:` output. Depth slice 5 adds native turn-loop
  `pre_api_request`/`post_api_request`/`api_request_error`, observer-only approval hooks,
  `pre_verify` verify-on-stop continuation, and committed-compaction `post_compaction` fire-sites
  (`crates/runtime/src/native_hooks.rs`); PM sync receipts + status/doctor/gc; pyproject plugin
  package installs; and consent-gated Node sidecar `npm ci`/`npm install` with the
  `HERMES_PM_NPM` seam. Depth slice 6 adds streaming/interim/subagent/`pre_transcription` hook
  fire-sites, child-spawn session env injection (terminal/execute_code/shell snapshot exclusion),
  dynamic `register_locale`/`register_locale_dir` plus manifest-only locale packs merged into RPC
  i18n, PM plugin-package uninstall tracking on remove/update, Node sidecar refresh on
  `plugins update --yes-node`, validated PyPI/npm mirror forwarding and pip release-age policy.
  Depth slice 7 adds the remaining native hook fire-sites: `gateway_platform_event` through
  `Platform::attach_platform_event_handler` / `GatewayRouter::attach_platform_event_hooks` with
  Telegram edits/reactions and Discord edits/deletes/thread create+rename normalization (router
  authorization, fail-closed, bounded author cache); `on_human_input_request`/`resolved` and
  `on_session_prompt`/`settled` from gateway `ApprovalRegistry`/`ClarifyRegistry` observers
  (injectable `PromptHookObserver`, ordered off-path `RuntimePromptHookObserver`,
  `LazyProfileHookRuntime` in the API server state, shared `HookedApprovalPrompt` /
  `HookedClarifyPrompt` wrappers for CLI interactive and RPC/ACP prompt surfaces) with
  force-redacted prompt/params payloads; and `transform_api_error_classification` invoked before
  the credential-pool classifier via `providers::pool::ErrorClassificationHook` /
  `classify_failure_with_hook`, with `PluginHost` implementing the trait and CLI/gateway/RPC model
  builders attaching the hook to pool-leased bindings.
  Remaining gaps listed in `crates/tools/src/plugins/GAPS.md` (kanban task/worker/dispatch-tick
  and room-member activity hooks, dashboard `/api/plugins/*` backend routes, top-level plugin CLI
  clap projection, manifest runtime Python dependency admission/kind routing/sandbox descriptor,
  uv workspace/generation PM depth and gateway API per-turn host reload) remain bounded gaps.
