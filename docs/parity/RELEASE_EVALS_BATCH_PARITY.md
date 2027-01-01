# Release tooling, docs, evals and batch/trajectory compression parity (depth 3)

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

## Depth 3 additions

This slice closes additional bounded seams on the same surfaces; all remain offline and injectable:

- **Batch runner** (`crates/runtime/src/batch_runner.rs`, `crates/cli/src/eval_cmd.rs`):
  - `ContainerImageProbe` seam (`NoContainerImageProbe`, `DockerCliImageProbe`, test scripted probe)
    and `prepare_container_image`/`task_env_overrides` port `_prepare_container_image`: Docker
    cache inspect, pull on miss, failure result text (500-char stderr slice), and per-task
    `{docker,modal,daytona,<env>}_image` + optional `cwd` overrides forwarded on `PromptRequest`
    (`env_overrides`).
  - `BatchScheduler` seam with `SequentialBatchScheduler`, bounded `ThreadBatchScheduler` (scoped
    native worker threads, first-error cancellation, deterministic input-order results, joined
    worker teardown) and `BatchRunner::with_scheduler`; scheduled results are sorted by batch_num
    before incremental checkpointing/merging regardless of simulated completion order.
  - `BatchApiKey` (`None`/`Static`/`Deferred`) and `BatchWorkerConfig`/`worker_config` mirror
    `_worker_config` deferred-provider credential dropping plus `platform` attribution
    (`"batch"` default, overridable); `platform`, `api_key` and task overrides are on
    `PromptRequest`.
  - `hermes eval batch-run --seed <u64>` routes toolset distribution sampling through
    `SystemRng::from_seed` (injectable deterministic RNG; unseeded keeps process RNG).
- **Trajectory compressor** (`crates/runtime/src/trajectory_compressor.rs`):
  - `TokenizerLoader`/`ApproxTokenizerLoader` (`from_loader`) and `EncodingTokenizer`
    (`with_encoder`, `encode_text`/`decode_tokens`; encoder token counts when configured).
  - Provider routing seams: `openai_compatible_base_url` host rewrites, `resolve_summary_route`
    (CallLlm vs OpenAiCompatible), `summary_http_request` (CallLlm omits `temperature` from create
    kwargs; custom endpoints include it and Bearer auth), `ProviderCredentials`,
    `SummaryProviderTransport` and `ProviderRoutedSummarizer` (configured-provider vs
    `api_key_env` fail-closed policy).
  - `TrajectoryScheduler` seam (`SequentialTrajectoryScheduler`, `ThreadTrajectoryScheduler`,
    test scripted scheduler) with concurrent directory processing, deterministic task/outcome
    ordering, per-trajectory timeout outcomes (dropped + failed + `AggregateMetrics.timeouts`),
    error preservation, and `python_json_dumps` spacing/escaping used by directory and JSONL output.
- **Evals**:
  - New `crates/runtime/src/eval_readtool.rs`: full-size deterministic hostile workspace builder
    (`build_hostile_workspace`/`build_hostile_workspace_with`, fixed-seed xorshift; injectable
    `FifoCreator` with `CommandFifoCreator`/`SkipFifoCreator`) and `render_readtool_label_report`
    (per-model headings, task tables, `t=`, `tk=`, MEAN rows, first-label deltas, `—` cells,
    error rows score 0 excluded from efficiency metrics, model filter, missing-label error).
  - New `crates/runtime/src/eval_ab.rs`: `AB_TASKS`, `build_ab_sandbox` (lightweight venv layout),
    `score_atof`, `score_ab_success`, `AbRunner` with injectable `ArmClient`/`AbSandbox` seams,
    resume-safe `meta.jsonl`, infra-crash skip, `render_ab_report` table/TOTAL, and
    `FixtureArmClient` (`files` materialization hook) for offline CLI runs.
  - New `hermes eval` actions: `readtool-report`, `readtool-workspace [--skip-fifo]`, `ab-run
    --fixture`, `ab-report`.
- **Release verification and docs**:
  - New `crates/cli/src/release_r2.rs`: pure SigV4 (`rfc3986_encode`, `canonical_query`,
    `canonical_request`, `string_to_sign`, HMAC-SHA256 `signature`, `auth_header`), content-type
    table, `r2_headers`, injectable `HttpTransport`/`R2Sleeper` `signed_request` retry
    policy and `R2Client` object URL/request helpers; vectors pinned to upstream `r2.py`.
  - New `crates/cli/src/release_channel.rs`: channel canonical JSON/duplicate-key decoder,
    identity/request/record/head/manifest validators, ETag `ChannelStore` trait +
    `MemoryChannelStore`, and preview `ChannelPublisher` create/allocate/promote state machine with
    authorization/qualification seams (`ChannelAuthorize`, `verify_build`).
  - New `crates/cli/src/release_waiver.rs`: waiver refs, record/validation, `caller_of`/`leg_of`,
    `excuse` (aggregator/coverage rules), `plan`, `apply`, `waived_green`, `release_note` and
    GitHub tag reads via injectable `GhRunner`/`WorkflowGraph` seams.
  - Bundled reviewed `windows_vm_proofs.json` (copied to `crates/cli/tests/fixtures/`) parsed by
    `bundled_windows_vm_proofs` and used as the `downloads-page` default when `--proofs` is absent.
  - Doc link checker auto-detects the sibling `i18n/zh-Hans/docusaurus-plugin-content-docs/current`
    mirror (`check_doc_links_with_mirror`, `default_zh_mirror`), falls back to EN routes with
    virtual relative-link rewriting, reports mirror-relative paths, and `release docs-links` adds
    `--mirror <DIR>` and `--en-only`.

## Remaining gaps / not ported

- **Batch runner**: live agent/model turn execution is still host-owned. The `num_workers` pool is
  an injectable native-thread `BatchScheduler` seam (not Python multiprocessing processes) and
  worker teardown is scoped-thread join/stop-on-first-error; `docker pull`/image inspection is
  exposed through `ContainerImageProbe` (`DockerCliImageProbe` exists but the CLI wires only the
  no-op probe). `hermes eval batch-run` still requires `--results-fixture` and fails prompt results
  absent from the fixture; `--seed` makes toolset sampling deterministic. Tool extraction uses JSON
  values rather than Python dicts.
- **Trajectory compressor**: the HuggingFace `AutoTokenizer` itself, live provider HTTP/async
  clients and Entra/Azure client behavior are not executed; only injectable
  `TokenizerLoader`/`EncodingTokenizer`, `ProviderCredentials`, `SummaryProviderTransport` and
  `ProviderRoutedSummarizer` request-shaping seams are ported. Directory concurrency uses bounded
  native threads with deterministic output ordering and cooperative per-trajectory timeout
  (a stuck sync summarizer worker is detached, not force-killed); Python's `random.sample` MT
  sequence is still not replicated (count semantics retained), and `effective_temperature_for_model`
  does not model provider-specific runtime-rejection caches.
- **Evals**: live A/B `hermes chat` execution, real workspace/DB fixture generators and hosted
  sandbox isolation are not executed; only injectable `ArmClient`/`AbSandbox` scaffolds, offline
  fixture CLI, deterministic hostile-workspace builder (fixed-seed xorshift, not Python's exact
  Mersenne Twister bytes; lightweight venv layout instead of a full interpreter copy), readtool
  per-model label report and scoring/report/receipt edges are ported. Synthetic transcript content
  matches the fact-planting shape but not Python's exact Mersenne Twister codes/bytes.
- **Release verification**: candidate assembly is local-handoff/metadata based and does not upload
  to R2 or build/publish feeds; bounded R2 SigV4 signing/transport and preview channel
  create/allocate/promote state machine are ported but not wired into an upload CLI. Protected
  stable/canary release lanes, channel retire/bootstrap, `stable.py` claim/final/controller
  orchestration and MSIX hashing/signing verification, Termux deb extraction remain unported. The
  waiver state machine is ported over injectable workflow-graph/`gh` seams, not a YAML workflow
  parser. Windows App Installer/Appx manifest parsing remains bounded attribute parsing (no full
  XML namespace/DTD/OPC edge handling). `downloads-page` now defaults to the bundled reviewed
  `windows_vm_proofs.json` registry.
- **Docs generation**: doc link checker now scans the sibling `i18n/zh-Hans` mirror (and accepts
  `--mirror`/`--en-only`); llms generation still does not execute the website prebuild Node
  orchestration, skill/plugin extraction or catalog generators.
- **Installer/launchers**: `install.sh`/`install.ps1`/`setup-hermes.sh` shell/PowerShell stages
  themselves are not executed; only manifest/argument/activation/launcher contract helpers are
  ported. Python distlib/Windows launcher minting, PATH/user-environment UAC and local launcher
  retirement behavior remain in the existing Windows uninstall/update repair seams (see
  `PACKAGING_OPERATIONS_PARITY.md`).
- **Cross-platform**: tests use Rust tempdirs/loopback-free operations and embedded source paths;
  Windows/macOS-only shell/launcher execution is covered through pure-string/contract tests, not
  live OS service/installer runs.
