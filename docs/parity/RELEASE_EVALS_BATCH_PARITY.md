# Release tooling, docs, evals and batch/trajectory compression parity (depth 2)

Upstream baseline: `NousResearch/Hermes Agent` at
`403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`).

This slice closes the bounded, deterministic parts of the release/docs/evals/batch gaps tracked in
`PORT_SPEC/TODO.md` and `PORT_SPEC/parity.md` ("installer/release/docs/evals/batch/trajectory
compressor"). Every surface runs offline with injectable seams: no live provider, network, R2,
signing key or wall-clock sleep is required by the Rust implementation or its tests. The live
agent/model loop for batch datasets, HuggingFace tokenizers and provider-backed trajectory
summarization remain explicit gaps (see the end of this document).

## Batch runner parity

Upstream references: `batch_runner.py`, `toolset_distributions.py`, `tests/test_batch_runner_checkpoint.py`,
`tests/test_batch_runner_discard_resume.py`, `tests/test_batch_runner_trajectory_redaction.py`.

- `crates/runtime/src/batch_runner.rs` ports the deterministic pipeline:
  - dataset JSONL loading (`prompt` field required; invalid JSON/non-object/promptless rows skipped
    with warnings; empty/missing dataset errors), `--max_samples` truncation, and `--chunk` batching;
  - tool stats extraction/normalization (`_extract_tool_stats`, `_normalize_tool_stats`,
    `_normalize_tool_error_counts`, `_merge_tool_stats`, `_tool_call_succeeded` including JSON
    `error`/nested `content.error`/`success:false` and non-JSON `Error:` rules), reasoning stats
    (`<REASONING_SCRATCHPAD>` or non-empty `reasoning`), failure-result shape, and prompt text
    extraction from flat/ShareGPT/chat rows (`_entry_prompt_text`);
  - worker semantics: skip checkpoint-completed indices, no-reasoning discard tombstones
    (`{"prompt_index","discarded":"no_reasoning","prompt"}`), normalized tool stats/error counts
    in batch rows, partial/failed status, fsync'd JSONL appends (including a newline guard when a
    previous writer left a row unterminated), and redacted trajectory leaves through an injectable
    `ValueRedactor` seam;
  - checkpoint round-trip (`checkpoint.json` atomic replace, corrupt/missing fallback, run-name
    reset, `last_updated`), incremental per-batch stats, content-based resume scan over all
    `batch_*.jsonl` (tombstones count, failed rows retried, non-dict lines ignored), redacted-prompt
    resume matching, and resume batching;
  - merge (`trajectories.jsonl`) with invalid JSON, non-object rows, hallucinated tool names and
    tombstones filtered, plus `statistics.json` with per-tool count/success/failure/success_rate/
    failure_rate, reasoning totals, duration and discarded count.
  - `PromptExecutor`, `ToolsetSampler`, `ValueRedactor`, and `Clock` are injectable seams. Hosts
    supply execution, distribution sampling and redaction (`hermes eval batch-run` supplies a
    deterministic results fixture and the shared `hermes_tools::session_export::redact_value`
    redactor).
- `crates/tools/src/toolset_distributions.rs` ports all 17 upstream distributions, JSON/CLI
  descriptions, `a+b` compound rolls, validation against the port's toolset registry, the
  highest-probability fallback, and a `DistributionRng` seam (plus a reproducible seeded RNG).

## Trajectory compressor parity

Upstream references: `trajectory_compressor.py`, `tests/test_trajectory_compressor.py`,
`tests/test_trajectory_compressor_async.py`.

- `crates/runtime/src/trajectory_compressor.rs` ports:
  - `CompressionConfig` defaults and YAML section mapping (`tokenizer`, `compression`,
    `protected_turns`, `summarization`, `output`, `processing`, `metrics`) with null `base_url`
    retaining the default;
  - protected head/tail selection, tool-pair boundary snapping, compressed-region planning,
    summary prompt formatting and long-value `elide_middle` extraction, compressed-trajectory
    assembly with optional system summary notice, per-trajectory metrics and aggregate metrics
    (`compression_region` key shape and rounding), exact `[CONTEXT SUMMARY]:` prefix handling and
    `finish_reason=length` failure;
  - provider host table and `codex` detection, `base_url_hostname`/`base_url_host_matches`,
    Kimi/OpenAI-reasoning/Gemini sampling temperature omission and fixed model temperatures;
  - summary request/response through injectable `Tokenizer`, `Summarizer`, `Sleeper` and `Clock`
    seams; retry accounting, deterministic exponential backoff, summary fallback text;
  - single-entry processing, sorted directory `*.jsonl` processing (skipping/keeping invalid lines
    like upstream), output writing, aggregate metrics file and deterministic timestamps; scalar or
    conversation-less entries pass through; invalid entry shapes count as failed while preserving
    the original row;
  - deterministic seeded file sampling (same count semantics; not Python's Mersenne Twister
    sequence).
- `hermes eval trajectory-compress` mirrors the script CLI (`--input`, `--output`, `--config`,
  `--target-max-tokens`, `--tokenizer`, `--sample-percent`, `--seed`, `--dry-run`) and adds an
  explicit `--summary-fixture <PATH>` offline seam. Dry-run requires no provider; non-dry-run
  without a fixture fails closed instead of silently emitting fallback summaries. The default
  tokenizer uses the upstream `len(text) // 4` fallback; the HuggingFace tokenizer is not ported.

## Eval fixture, scoring and report edges

Upstream references: `evals/compaction/{fixtures,report}.py`,
`evals/readtool/tasks.py`, `evals/session_search_schema/{tasks,report}.py`,
`evals/shared_gateway/verify_receipt.py`.

- `crates/runtime/src/eval_harness.rs` ports:
  - compaction fixture token estimation (chars/4 with tool-call JSON), transcript loading/capping
    with trailing tool-call trimming, and deterministic synthetic transcript generation;
  - all nine read-tool task ids/prompts/timeouts and their exact substring/regex/partial-score
    graders; all six session-search schema tasks and pure answer oracles (including the
    un-backticked `@session:` link rule without lookbehind regexes) plus system prompt;
  - session-search JSONL report aggregation and exact terminal table/total formatting;
    compaction scorecard sorting/table/markdown rendering; read-tool metric aggregation with
    errored rows scoring 0 and excluded from efficiency metrics;
  - shared-gateway receipt coverage/evidence verification (schema, SHA/OS, isolation/dispatch/
    process/model-boundary guards, manifest/case set equality, passing assertions and non-empty
    in-root evidence files).
- `hermes eval` exposes `session-search-report`, `compaction-report`, `grade` (readtool or
  session-search, text or file answer, JSON output), and `verify-gateway-receipt`. Batch replay is
  exposed as `hermes eval batch-run` with `--results-fixture`; live model execution is not wired.

## Release candidate, checksum/provenance and Windows packaging edges

Upstream references: `scripts/releases/{stable,versioning,handoff,bundle_env}.py`,
`scripts/releases/desktop_targets.py`, `scripts/bundles/release_artifacts.py`,
`scripts/bundles/msix_autoupdate.py`, `scripts/termux/deb_version.py`, `scripts/releases/r2.py`
(layout helpers).

- `crates/cli/src/release_candidate.rs` ports:
  - release tag/deb/Windows version derivations (`canary`/`commit` stamped epochs and quads,
    stable `year.hour_of_year.second_of_hour.0`, four-part 16-bit-bounded Windows versions) and
    release identity gates;
  - strict candidate/receipt validation (`validate_candidates`, `validate_receipt`): schema/tag/
    commit/archive/epoch binding, HTTPS-or-loopback public base, immutable archive URL checks with
    percent-decoding traversal refusal, target uniqueness, platform row rules (macOS team/version/
    ZIP, Windows publisher/applicationId/executableVersion/MSIX bundle, Termux deb version,
    legacy commit-build rules), identity/digest checks, receipt exact-target groups and
    accepted-smoke shape/absent-target rules;
  - desktop transition planning, baseline coverage and receipt transition planning (identity/
    signing/publisher preservation, build change, increasing Windows/semver versions);
  - bundle environment validation/assignment parsing and canonical JSON/digest/provenance receipt;
  - local handoff staging/validation (schema 1/2, safe relative paths, duplicate/digest/size
    checks, symlink/escape refusal), candidate manifest assembly from local handoffs +
    `metadata-*.json` rows with digest-checked metadata and universal Windows bundle selection;
  - `SHA256SUMS` generation/verification with local digest/size checks, and candidate provenance
    receipt with pinned manifest digest;
  - `select_windows_bundles`, per-arch/universal `.msixbundle` manifest validation from ZIP
    `AppxMetadata/AppxBundleManifest.xml` identity/application architectures, and App Installer
    XML render/write/parse (automatic/pinned policies, namespace/identity validation).
- New `hermes release` actions: `validate-candidate`, `assemble-candidate`, `transition-plan`,
  `write-checksums`, `verify-checksums`, `app-installer`. Existing `verify-candidate`,
  `verify-stamp`, `verify-mac-feed`, `verify-blockmap`, `verify-signed`, `verify-update-zip`
  behavior is unchanged.

## Documentation and downloads metadata generation

Upstream references: `website/scripts/generate-llms-txt.py`,
`website/scripts/check_doc_links.py`, `scripts/releases/downloads_page.py`.

- `crates/cli/src/release_docs.rs` ports:
  - `llms.txt`/`llms-full.txt` generation: curated sections/order, absorption of uncurated pages
    (including "More"), skill catalog exclusion, frontmatter title/description parsing, H1/slug
    title fallback, MDX import/export stripping, and exact `<!-- source: ... -->`/separator shaping;
  - doc link check/fix: route map with frontmatter `slug`/index handling, fenced/inline-code
    skipping, `/docs` normalization and non-doc route exemptions, generated-page filters,
    relative-link rewriting preserving anchors/queries, unresolved-target reporting and identical
    check/fix output/exit codes;
  - downloads page rendering: asset regex/valid target/ext priority/version filtering, desktop vs
    light tables, Windows auto-update verified label gated on receipt digests + both-architecture
    VM proofs, smoke rows/HTML/markdown, commit-claim rows, incomplete-job diagnostics, bundle
    environment overrides, attempt-ref warnings, HTML escaping and channel/commit page variants;
    `recorded_build`/`supersedes` (canary timestamps and semver ordering).
- New `hermes release` actions: `docs-index`, `docs-links`, `downloads-page`.

## Installer and launcher helper parity

Upstream references: `scripts/install.sh`, `scripts/install.ps1`, `scripts/_activation.py`,
`hermes_cli/_launchers.py`.

- `crates/cli/src/installer_helpers.rs` ports the exact `install.sh` stage manifest protocol
  (`protocol_version`, nine ordered stages, desktop product title variant, dispatchable `desktop`
  stage record), POSIX/PowerShell installer option parsing/aliases/value validation/channel
  errors/exit codes and help text, activation command selection (Windows/Git-Bash/shell) and
  activation-required message, launcher entry-point table, POSIX shell quoting/launcher body/env
  export helpers, runtime-command argv shape and `--print-runtime-command` argument parsing.
- New `hermes release installer-manifest [--include-desktop]` prints the exact compact manifest.

## Deterministic tests and differential harness

Rust tests:

- `crates/runtime/src/trajectory_compressor.rs` unit tests (config mapping, metrics/aggregate
  shapes, protected indices, boundary snapping, extraction truncation, finish_summary, provider
  host/temperature rules, retries/fallback/no-sleep, entry passthrough, directory outputs/metrics,
  deterministic sampling).
- `crates/runtime/src/batch_runner.rs` unit tests (tool/reasoning extraction & normalization,
  prompt text shapes, checkpoint atomic/corrupt/missing, content scan/tombstones/failed rows,
  redaction boundary + redacted resume matching, discard tombstone, full merge/filter/stats,
  resume skip, worker checkpoint index skip, merge bad lines, builder distribution/max_samples).
- `crates/runtime/src/eval_harness.rs` unit tests (fixture tokens/cap/synthetic transcript,
  all readtool graders, session-search oracles/report, compaction report, gateway receipt
  verification).
- `crates/tools/src/toolset_distributions.rs` unit tests (inventory, compound/independent rolls,
  fallback first-highest, errors/info formatting).
- `crates/cli/src/release_candidate.rs`, `crates/cli/src/release_docs.rs`,
  `crates/cli/src/installer_helpers.rs` unit tests (version derivations, candidate/receipt rules,
  transitions, bundle env, handoff staging, AppInstaller/Appx manifest validation, assembly/
  checksums/digest/provenance, llms index/full, link check/fix, asset tables/HTML/commit pages,
  Windows autoupdate proofs, manifest protocol/args/activation/launcher helpers).
- `crates/cli/tests/release_evals_cli.rs`: end-to-end CLI coverage for trajectory compression,
  batch fixture replay/redaction/discard/resume, eval grading/reports/receipt verification,
  release candidate validation/checksums/AppInstaller/downloads page/docs index+links/installer
  manifest.

Differential harness scripts (deterministic, no live credentials):

```sh
python3 tests/compare_trajectory_compressor.py \
  --upstream /Users/rachelbernadsky/tmp/hermes-agent-upstream \
  --rust-binary target/debug/hermes
python3 tests/compare_batch_runner.py \
  --upstream /Users/rachelbernadsky/tmp/hermes-agent-upstream \
  --rust-binary target/debug/hermes
python3 tests/compare_eval_harness.py \
  --upstream /Users/rachelbernadsky/tmp/hermes-agent-upstream \
  --rust-binary target/debug/hermes
python3 tests/compare_release_docs_installer.py \
  --upstream /Users/rachelbernadsky/tmp/hermes-agent-upstream \
  --rust-binary target/debug/hermes
```

`compare_trajectory_compressor.py` stubs only optional UI/provider imports and loads upstream's
pure compression marker/retry/URL helpers; compares compressed trajectories, metrics and
compression regions for compressed/skipped/no-notice cases. `compare_batch_runner.py` patches
upstream `_process_single_prompt` and compares batch rows (projected to a common tool inventory),
tombstones, merged trajectories, statistics and resume behavior. `compare_eval_harness.py`
compares 35 task-oracle gradings, exact session-search report text, compaction scorecard
table/markdown and gateway receipt verification. `compare_release_docs_installer.py` compares
`install.sh --manifest` output, exact llms index/full files and doc link check/fix behavior.

## Remaining gaps / not ported

- **Batch runner**: live agent/model turn execution, multiprocessing pool parallelism/worker
  process teardown, container image probing/pull, callable API-key worker handling and platform
  attribution are not wired. `num_workers` is accepted for config parity but execution is
  sequential. `hermes eval batch-run` requires `--results-fixture` and fails prompt results absent
  from the fixture. Toolset sampling in that CLI uses the process RNG (deterministic unit/harness
  seams are available as `DistributionRng`). Tool extraction uses JSON values rather than Python
  dicts.
- **Trajectory compressor**: HuggingFace tokenizer loading/encoding, live provider client
  routing (including Entra/Azure async-client behavior), asynchronous concurrent directory
  processing, per-trajectory timeout/error cancellation, Python-random seeded sampling sequence
  and exact Python `json.dumps` whitespace formatting are not replicated. Sampling output order
  differs for the same seed (count semantics retained). `effective_temperature_for_model` covers
  the bounded family rules (Kimi, OpenAI reasoning families, Gemini 3.6+ heuristic, Arcee) but not
  provider-specific runtime-rejection caches.
- **Evals**: live A/B runners, real workspace/DB fixture generators and hosted sandbox isolation
  are not executed; only deterministic fixture/scoring/report/receipt edges are ported. Readtool
  report's per-model label printing and upstream `readtool/fixtures.py` hostile workspace builder
  are not ported; synthetic transcript content matches the fact-planting shape but not Python's
  exact Mersenne Twister codes/bytes.
- **Release verification**: candidate assembly is local-handoff/metadata based and does not upload
  to R2 or build/publish feeds; Windows App Installer/Appx manifest parsing is bounded attribute
  parsing (no full XML namespace/DTD/OPC edge handling), no MSIX hashing/signing verification, no
  Termux deb extraction, no R2 SigV4 transport, channel record/channel publish state or
  `stable.py` claim/waiver/controller orchestration. `downloads_page` VM proof verification takes
  an explicit proofs path (no bundled `windows_vm_proofs.json` copied into this port).
- **Docs generation**: doc link checker supports a single docs root (no `i18n/zh-Hans` mirror
  scan); llms generation does not execute the website prebuild Node orchestration, skill/plugin
  extraction or catalog generators.
- **Installer/launchers**: `install.sh`/`install.ps1`/`setup-hermes.sh` shell/PowerShell stages
  themselves are not executed; only manifest/argument/activation/launcher contract helpers are
  ported. Python distlib/Windows launcher minting, PATH/user-environment UAC and local launcher
  retirement behavior remain in the existing Windows uninstall/update repair seams (see
  `PACKAGING_OPERATIONS_PARITY.md`).
- **Cross-platform**: tests use Rust tempdirs/loopback-free operations and embedded source paths;
  Windows/macOS-only shell/launcher execution is covered through pure-string/contract tests, not
  live OS service/installer runs.
