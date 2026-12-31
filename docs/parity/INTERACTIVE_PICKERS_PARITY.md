# Interactive CLI pickers and configuration workflows — parity notes

Upstream reference: pinned checkout `403e2102` (`hermes_cli/subcommands/{model,moa,fallback,setup}.py`,
`hermes_cli/main.py:select_provider_and_model`, `hermes_cli/model_setup_flows*.py`,
`hermes_cli/auth_model_picker.py`, `hermes_cli/moa_cmd.py`, `hermes_cli/fallback_cmd.py`,
`hermes_cli/config.py`, `hermes_cli/setup.py`).

This change adds an injectable line-oriented prompt layer and wires the interactive CLI
configuration surfaces on top of the existing non-interactive commands and config writers.

## Implemented

### Injectable prompt/console (`crates/cli/src/prompt.rs`)

- `Console` owns an arbitrary `BufRead` + `Write`; the binary uses real stdio and unit tests use
  `Cursor` + `Vec<u8>`.
- Prompt primitives mirror upstream fallbacks: bracketed-paste marker stripping, trimmed reads,
  EOF/cancel handling, numbered `choose` with default marker and invalid-input retry messages
  (`Please enter a number`, `Please enter 1-N`), `[y/N]` confirmation, and a push-back slot so a
  "Keep" answer on a key menu does not swallow the next scripted menu choice.

### `hermes model` picker (`crates/cli/src/model_cmd.rs`, `model_setup.rs`)

- Preserves `--json`, `--refresh`, the current model/provider summary and registered-provider list.
- Provider menu shows auth status (`(authenticated)` / `(not configured)`) and current marker;
  accepts numeric choices, provider slugs and aliases (`deepseek-chat`, `or`, `muse`, custom names,
  `custom:<slug>`, `custom`, `reasoning`, `cancel`). Honors `model_catalog.excluded_providers`
  (slug or alias) and hidden profiles.
- API-key providers prompt for the provider key env when unconfigured and save it to the profile
  `.env`; profile-stored keys offer upstream `[K]eep / [R]eplace / [C]lear` (ambient process-env
  keys are shown masked without rewriting `.env`); pooled credentials and no-credential LM Studio
  are accepted without prompting.
- OAuth providers: logged-out `openai-codex`, `xai-oauth`, `qwen-oauth` and `minimax-oauth` stop
  with `hermes auth add <provider>` guidance. `nous` runs the device-code login with
  `--portal-url`, `--inference-url`, `--client-id`, `--scope`, `--no-browser` and `--timeout`
  forwarded to `oauth::nous_device_login_with`, persists the singleton/pool credential, then
  selects from the curated catalog.
- Model menu keeps current-first deduplicated ordering, custom model entry and skip; direct model
  aliases resolve from `model_aliases:` (objects) then `model.aliases:` (objects/strings), carrying
  the alias endpoint and `${VAR}`/inline credential. The custom-model prompt also accepts aliases.
- Model menu pricing columns: when the profile's cached models.dev catalog has cost data for the
  offered models, the numbered menu prints `In`/`Out` per-Mtok columns, `★`/discount percent and
  `was input/output` sale chrome for Nous rows (upstream `auth_model_picker.ModelPicker`); cold
  catalogs render the existing unpriced menu byte-for-byte. `hermes fallback add` and the
  auxiliary-model provider picker reuse the same cached-pricing renderer.
- Custom endpoint wizard: URL validation (`http://`/`https://`), current URL/key defaults,
  local `/v1` hint, bounded live `/models` verification through the injectable
  `EndpointProbeRunner` seam (`crates/providers/src/endpoint_probe.rs`: primary base then
  `base±/v1`, bearer or Anthropic headers, chat-model filtering), verified/unverified copy,
  fallback working base URL detection and save, detected-model confirm/select menu, manual
  model fallback, API compatibility mode picker (auto/chat/codex/anthropic), model name, context
  length parsing (`128k`, `128,000`, invalid warning), display name, endpoint-scoped `.env` key
  reference (`secret_refs::endpoint_api_key_env`, reusing an existing Hermes-written
  `known_endpoint_key_env`, repointing shared legacy env names, and refusing cross-endpoint
  overwrites), `custom_providers` upsert without inlining the key, and reasoning effort
  selection.
- Anthropic auth submenu (`_model_flow_anthropic` / `_anthropic_authenticate`): existing env,
  pool or Claude Code credentials offer use/reauthenticate/cancel (default reuse on blank/EOF);
  new auth offers `Claude Pro/Max subscription (OAuth login)` (links valid Claude Code
  credentials, runs `claude setup-token` on a TTY via `HERMES_CLAUDE_BIN`/PATH when installed, or
  accepts a pasted `sk-ant-oat...` setup-token, clearing the API-key slot), an Anthropic API key
  (saved to `.env`, clearing the setup-token slot), or cancel. Non-TTY runs never spawn the
  interactive Claude CLI and fall back to the install guide + paste prompt.
- Nous OAuth login forwards `--ca-bundle` / `--insecure` into the shared OAuth client
  (`oauth::LoginOptions::{ca_bundle,insecure}`, also exposed on `hermes auth add nous --ca-bundle
  --insecure`): invalid PEM bundles fail closed, missing bundle paths fall back to the default
  trust store like upstream, and `insecure` wins over a bundle.
- Custom-endpoint context feedback: a blank context prompt now reports the offline resolver's
  result (`Context length auto-detected: 128K tokens`) or the 256K default notice without writing
  an override into config.
- Portal free-tier partitioning: when the cached Nous pricing map is present and the account state
  marks a free tier (`account_tier: anonymous`, `paid_service_access: false` or `is_free_tier`),
  the picker renders non-free models in the unnumbered unavailable block with the upgrade footer
  and refuses selection when no free models are available; paid accounts and cold catalogs render
  unchanged.
- Named `custom_providers` / `providers.<key>` entries preserve raw `${VAR}`/`key_env` references
  (no plaintext secret in config.yaml), update the selected model/default_model and clear stale
  primary route fields when persisted.
- Post-pick reasoning ladder (`minimal..ultra`, disable, skip) persists `agent.reasoning_effort`;
  a standalone "Reasoning effort for the current model..." action updates it without changing the
  model route. `moa` provider entry lists presets and selects one.
- `fallback add` reuses the picker with reasoning disabled so it never mutates the primary route.

### Auxiliary-model menu (`crates/cli/src/model_setup/aux_config.rs`)

- `hermes model`'s provider menu includes `Configure auxiliary models...` (`aux-config` /
  `auxiliary` aliases), opening a looping numbered task menu for the 14 upstream built-in
  auxiliary tasks (`vision`, `compression`, `approval`, `mcp`, `title_generation`, `review`,
  `memory_query_rewrite`, `tts_audio_tags`, `voice_chat`, `triage_specifier`,
  `kanban_decomposer`, `profile_describer`, `curator`, `group_router`), a top-level `delegation`
  row, `Reset all to auto` and `Back`. Current routes render like `_format_aux_current`
  (`auto`, `provider · model`, `custom (host/path)`, reasoning suffix with YAML `false` shown as
  `none`).
- Selecting a task offers `auto` (marked when current), configured providers with model counts,
  `Custom endpoint (direct URL)` and `Back`. Provider picks reuse the cached pricing menu and
  persist `provider`/`model`/empty `base_url`/`api_key`, clearing stale `key_env`/`api_key_env`/
  `api_mode`/`api` pointers when the route changes. Reasoning effort (minimal..ultra, disable,
  provider default / inherit parent, skip) is prompted only for tasks whose defaults carry
  `reasoning_effort` (not `review` or `memory_query_rewrite`); `delegation` writes its top-level
  block with `auto` stored as an empty provider.
- Custom endpoints prompt base URL, optional model and API key; a literal key is saved to the
  profile `.env` under `secret_refs::aux_api_key_env(task)` and config stores only the
  `${ENV}` reference, while existing references stay intact. All writes go through the
  comment-preserving editor and preserve timeouts and other task/delegation settings.
- `Reset all to auto` clears routing fields for changed built-ins plus delegation while keeping
  tuned timeout/concurrency settings, and reports the changed task count or the all-clear
  message. EOF/`Back` leave config untouched; `hermes fallback add` still discards the
  auxiliary menu action without adding a fallback.

### MoA configure (`crates/cli/src/moa_cmd/configure.rs`, `moa_cmd.rs`)

- `hermes moa configure [name]` lists only configured providers with selectable models (`moa`
  excluded), loops reference slots until the default "Done", picks the aggregator, preserves extra
  preset fields and existing per-reference `enabled`, writes `moa.presets.<name>` and
  `moa.default_preset` through the comment-preserving writer, prints the aggregator billing
  mismatch notice and the updated preset list.
- No configured providers fails with upstream's `hermes model` guidance. Legacy flat configs and
  new named presets seed from the default preset.

### Fallback validation (`crates/cli/src/fallback_cmd.rs`)

- Same-deployment checks now mirror `agent/backend_identity.py`: provider+model match with base
  URLs distinguishing only when both are explicit; same-URL shim aliases dedupe unless both are
  first-class providers.
- Chain writes reload config after the picker so custom-provider/credential side effects are not
  clobbered; duplicate/same-primary selections leave the chain untouched.

### Session picker (`crates/cli/src/sessions_cmd.rs`)

- Bare `hermes sessions` follows upstream `cmd_sessions`: interactive `browse` on a terminal,
  `list` otherwise; explicit `sessions browse` / `hermes browse` always open the line picker.
- The numbered fallback mirrors upstream's copy (`Browse sessions ...`, `Select [1-N]`,
  `Invalid input...`, `Invalid selection...`, `Resuming session: <id>`) through the injectable
  `pick_session_with_io` seam, retries invalid input, handles EOF/blank/`q`/`quit`/`exit`, and
  supports `/text` filtering over title, preview, id, source and workspace.

### Config migration and setup flows (`crates/cli/src/config_interactive.rs`, `setup_cmd.rs`)

- `hermes config migrate` now runs the interactive required-env prompt path (upstream
  `REQUIRED_ENV_VARS` is empty, `missing_required_env` shares the unset lookup with the prompt
  loop), the new-optional-env offer (password-marked entries use masked prompts) and the
  skill-settings offer (`skills.config.<key>`, prompt/default/fallback warning) through the
  injectable console.
- Bounded `hermes setup` command: parser matches upstream flags (`section` choices,
  `--non-interactive`, `--reset`, `--reconfigure`, `--quick`, `--portal`). Implemented sections:
  `model` (shared `hermes model` flow), `agent` (max iterations, tool progress, compression
  threshold), `telemetry` (shared-metrics consent), `terminal` (`setup_terminal.rs`: local,
  Docker/Podman with egress firewall prompt, Modal credentials, Daytona key, SSH target with
  optional bounded connection test, Vercel Sandbox image/persistence/resources/auth and
  `.vercel/project.json` defaults, all writing comment-preserving config and profile `.env`
  values), `tools` (delegates to the numbered `tools_ui` on the same console stream), `--portal`
  one-shot Nous login + model pick, `--reset` with pre-setup backup, non-interactive guidance.
  `tts` and `gateway` still fail with an explicit not-ported error.

## Tests

- `crates/cli/tests/interactive_pickers.rs`: scripted-stdin subprocess tests covering provider
  alias/auth status/key entry/clear/replace, custom endpoint URL/key/mode/model/context/reasoning,
  live loopback endpoint probing (detected model selection, verified/unverified copy, working
  `/v1` fallback base URL save, known key-env reuse and cross-endpoint overwrite refusal),
  Anthropic auth submenu (API-key save, pasted setup-token, existing env reuse, Claude Code
  auto-detection), raw env-reference preservation for legacy and keyed custom providers, model
  aliases and custom models, cached pricing columns, excluded providers and logged-out OAuth,
  loopback Nous device-code login flags and persistence, auxiliary-model task
  pinning/custom endpoint env reference/delegation top-level writes/memory_query_rewrite
  no-reasoning/reset-all preserving settings/task auto reset, MoA configure (preserve
  extras/enabled, add named preset, missing providers), fallback add (duplicates/primary/custom
  model/custom endpoint reload), config migrate optional env and skill prompts, setup
  model/agent/telemetry/terminal/tools/reset/non-interactive/errors, and the `model --json`
  non-interactive surface.
- `crates/cli/tests/sessions_browse.rs`: scripted-stdin session picker selection, invalid-input
  retry, `/text` filtering, cancel/EOF, empty-store output and bare `sessions` non-TTY list
  fallback; `sessions_cmd` unit tests cover the injectable picker seam and default-action choice.
- `crates/providers/src/endpoint_probe.rs` unit tests (scripted runner): primary/fallback base
  URL candidates, bearer vs Anthropic headers, chat-model filtering/deduplication, unverified
  result shape, LM Studio root normalization, embedding filtering, reachable-empty, auth
  rejection and malformed/transport failures; `crates/config/src/secret_refs.rs` tests cover
  known/shared endpoint key envs and comment-preserving repointing.
- Unit tests in `prompt.rs`, `model_setup.rs`, `model_setup/aux_config.rs` (current-route
  formatting, reasoning-capability task list, custom-origin comparison), `config_interactive.rs`,
  `setup_cmd.rs`, `setup_terminal.rs` (backend prompts, env/config writes, secret non-echo, SSH
  binary override, Vercel project discovery), `tools_ui.rs` (shared metrics row, console stream
  adapter) and `providers/src/picker.rs` (pricing/sale rendering preserving unpriced output)
  exercise injected `Console` input/output without global stdio or sleeps.

## Remaining gaps

- Curses/arrow-key TUI navigation (Escape/Left navigation, radio lists) is not ported; the
  numbered/injected line prompt is used everywhere. `claude setup-token` spawning is TTY-gated
  (or explicit `HERMES_CLAUDE_BIN`) so scripted/non-interactive runs stay deterministic.
- Codex CLI ambient-login auto-import during `hermes model` is intentionally absent: upstream
  removed shared-file auto-import (#12360) and keeps explicit adoption in
  `hermes auth add openai-codex --from-cli`, which this port implements. Live Portal
  `freeRecommendedModels`/`paidRecommendedModels` recommendation fetching and usage-window plan
  gauges remain dashboard/JSON surfaces; the picker's tier partition reads the cached models.dev
  registry offline. Named custom provider model discovery remains on-demand through the
  edit/config surfaces rather than the picker.
- `hermes setup tts|gateway` and the full setup summary/Tool Gateway opt-in remain open.
- `hermes setup terminal` does not install Python SDK extras or offer Modal managed-subscription
  mode; plugin-registered terminal backends are not listed. Vercel's existing Vercel access token
  is kept when the secret prompt is left blank rather than shown as a default.
