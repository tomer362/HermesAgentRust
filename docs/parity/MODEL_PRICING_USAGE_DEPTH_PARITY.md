# Model pricing, live catalogs, actual cost and auxiliary usage depth

Upstream source: pinned `403e2102` checkout of `NousResearch/hermes-agent`:
`agent/usage_pricing.py`, `hermes_cli/models_pricing.py`, `gateway/session_usage.py`,
`agent/aux_accounting.py`, `agent/auxiliary_client.py`, `persistence/sqlite/_schema.py`,
`persistence/sqlite/conversation/_store/usage.py`,
`persistence/sqlite/conversation/usage_analytics.py` and
`hermes_cli/web_routers/analytics.py`.

This branch is a bounded extension over the existing session usage accounting, provider pricing
cache/display layer and dashboard analytics. Existing provider routing, catalog metadata and
durable per-call accounting behavior are preserved.

## Implemented

### Bundled pricing routes, served tiers and fast mode (`crates/runtime/src/pricing.rs`)

- Official-docs snapshot additions:
  - OpenAI GPT-6 Astra / Sol / Luna, GPT-6.1 Sol and GPT-6.2 Astra / Sol rows with the
    272K whole-request context tier; `-pro` / `-900k` aliases and `-900k` stripping on the
    official OpenAI endpoint.
  - Bedrock on-demand rows for current Claude families (Opus 4.6/4.7/4.8, Opus 5/5.5,
    Fable 5.2, Sonnet 4.5/4.6/5, Haiku 4.5) and Amazon Nova Pro/Lite/Micro, with Bedrock
    region-prefix (`us.`, `eu.`, `global.`, `apac.`, ...), dotted-version and
    date/revision-profile normalization (`-20250514-v1:0`).
  - Fireworks Standard and distinct fast/turbo router rows
    (`accounts/fireworks/routers/kimi-k2p6-fast`, ...), including host inference for
    `api.fireworks.ai`.
  - MiniMax (`minimax`, `minimax-cn`) `minimax-m2.7` rows and host inference.
  - Anthropic dedicated `claude-opus-4-8-fast` snapshot row and fast-mode rate card for
    Opus 4.8 / Opus 5 / Opus 5.5 / Fable 5.2 / Mythos 5.2 (`usage.speed == "fast"`).
  - OpenAI served service tiers: `ultrafast` rows for GPT-6 Astra / GPT-6.1 Sol and
    GPT-6.2 Priority 2x / Ultrafast 3x (discount through 2027-03-01 08:00 UTC) then 6x,
    with deterministic `estimate_usage_cost_at` / `usage_record_at` clockeable variants.
    Only the tier the provider reports as *served* is billed; a requested tier that was
    downgraded stays Standard.
- Provider adapters now pass their configured provider name into billing routes, parse
  response-level `service_tier` (Chat Completions and Responses, buffered and streamed),
  `usage.speed == "fast"`, and provider-reported actual cost (`usage.cost` /
  `usage.total_cost`, e.g. OpenRouter). Anthropic Messages sends `speed: "fast"` for
  fast-capable models when the requested tier is priority/fast.

### Actual cost accounting (`crates/contracts`, `crates/runtime`, `crates/sqlite`)

- `TokenUsage` carries non-serialized-when-default `service_tier`, `fast_mode` and
  `actual_cost_usd`; `TokenUsage::merge` folds continuation attempts consistently across
  runtime, gateway, ACP, RPC and subagent paths.
- `UsageRecord.actual_cost_usd` is populated from provider-reported cost, with
  `cost_status = "actual"` / `cost_source = "provider_generation_api"` when present.
- SQLite `apply_usage` / `record_model_usage` now update `session_metadata.actual_cost_usd`
  and `session_model_usage.actual_cost_usd` with upstream delta/absolute semantics.
  `SessionUsageTotals`, `ModelUsageRow`, `UsageSummary` and `ModelUsageSummary` expose the
  billed figure; absent actual costs stay `NULL`/`0` and preserve existing estimates.

### Live pricing catalogs (`crates/providers/src/live_pricing.rs`)

- Injectable `PricingJsonSource` seam plus bounded `HttpPricingJsonSource` (HTTPS or
  loopback HTTP, no redirects, timeout, JSON body).
- Parsers for OpenRouter `prompt`/`completion`, Nous Portal sale chrome
  (`pricing.original`, billing mode, usage multiplier, display name, tools/generation
  flags), Vercel AI Gateway `input`/`output`, Kilo Gateway (`isFree` zeroing and `-1`
  sentinel skipping), Novita per-million 0.0001-USD units and DeepInfra tagged-chat
  `metadata.pricing`.
- Fetch-or-cache integration with the existing `PricingCache` keyed by endpoint + hashed
  credential fingerprint, failed-fetch 120 s backoff, credential rotation isolation and the
  Nous 300 s catalog TTL. `peek_provider_pricing` is a no-I/O hot-path read.
- CLI `hermes model --json --refresh` (and loopback fixtures) layers live rows over the
  models.dev cache; dashboard `GET /api/model/options?refresh=1` fetches configured
  providers and non-refresh reads peek the process cache. Unconfigured non-loopback
  providers are never dialed.
- Background prewarm/daily schedule (`PricingPrewarmer`,
  `crates/providers/src/live_pricing.rs`): injectable `PricingCache`/`PricingJsonSource`/
  `Clock`/`BackgroundWorker` seams; one live worker per profile + endpoint-scope set
  (`hermes-picker-pricing-prewarm`), duplicate in-flight calls reuse it, endpoint rotation or
  credential change starts a new scope, and warm cache hits do not re-fetch. Failed fetches
  keep the 120 s failed-catalog TTL. `maybe_daily_prewarm` forces a refresh at most once per
  24 h per profile (`DAILY_PRICING_REFRESH_SECONDS`), with the gateway catalog watcher running
  it on its TTL cadence and dashboard non-refresh model-options reads starting the non-forced
  prewarm through `DashboardState` (tests inject `ManualWorker`/fake source).

### Auxiliary usage and durable/gateway reporting

- `AuxiliaryTaskClient` (goal judge, `/loop --until` judge, `/goal draft`) now records
  `session_model_usage` rows under `goal_judge` when a session ID is present, without
  touching session counters or route; provider label, model, tokens, cost and base URL are
  recorded best-effort through the shared auxiliary recorder.
- Vision/video tool calls parse OpenAI-compatible, Anthropic and Gemini usage (including
  cache/reasoning counters and provider actual cost) and record under the `vision` task
  when the toolset is bound to a session. Compaction (`compression`) and background review
  (`background_review`) accounting are preserved.
- `hermes_sqlite::usage_analytics_report` adds the dashboard analytics reads: local-day
  daily series, per-call route attribution (`task=''`) with auxiliary rows folded into
  matching `(model, provider)` pairs (aux-only models get their own row), per-task
  summary, tool-call attribution by route (by-model fallback), zero-usage session-only row
  folding and sessions-aggregate fallback for older stores. `GET /api/analytics/usage` and
  `GET /api/analytics/models` now return daily series, per-task breakdown, route providers,
  actual cost and auxiliary-model rows instead of empty placeholders; model cards also
  resolve models.dev capability metadata and totals count distinct merged model names.
- Gateway and CLI durable accounting share the same per-call path and now both persist
  provider actual cost (covered by loopback CLI and gateway tests).

### One-time legacy seed migration (`crates/sqlite/src/lib.rs`)

- `initialize_session_schema` stamps a `state_meta` marker
  (`migration.session_model_usage_seed_v1`) and, once, backfills `session_model_usage`
  from `session_metadata` aggregate counters with `INSERT OR IGNORE` (newer per-model rows
  win), matching upstream `_SESSION_MODEL_USAGE_V20_SEED_SQL`. Zero-usage sessions are
  skipped, legacy metadata tables without `started_at`/`ended_at` are supported, and
  session recovery clears the staged marker before copying source tables so a recovered
  legacy store still runs the seed and source `state_meta` rows copy cleanly.

## Deterministic tests

- `crates/runtime/src/pricing.rs`: Bedrock normalization/rows, Fireworks fast router and
  MiniMax rows, GPT-6 context tiers/aliases, served Priority/Ultrafast rows (including the
  GPT-6.2 discount cutoff), Anthropic fast mode, provider actual cost record.
- `crates/providers/tests/model_pricing_depth.rs`: loopback OpenRouter/ Nous/ Kilo catalog
  fetches, cache hit, credential rotation, failed-fetch TTL and recovery, Nous TTL, sale
  chrome, Gateway/Novita/DeepInfra parsers.
- `crates/providers/tests/provider_refresh_depth.rs`: pricing prewarm single-flight dedupe,
  endpoint rotation scope, daily forced schedule, cache-hit no-refetch and failed-catalog TTL
  with fake clock/source/worker; plus models.dev/manifest SWR and account-usage warmer tests.
- `crates/providers/src/live_pricing.rs`: upstream endpoint URL shapes, parser sentinels,
  HTTPS/loopback-only validation.
- `crates/providers/src/auxiliary_client.rs`: loopback goal-judge call records a
  `goal_judge` breakdown row without touching session counters.
- `crates/providers/src/model/anthropic.rs`: priority tier sends `speed: "fast"` only for
  fast-capable models.
- `crates/tools/tests/media_tools.rs`: loopback vision call records `vision` usage,
  cache/reasoning counters and provider actual cost.
- `crates/cli/tests/model_cli.rs`: `hermes model --json --refresh` loopback live pricing
  overrides stale models.dev rows.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: dashboard refresh fetch
  and cached-only peek with the loopback server stopped; non-refresh model options trigger
  injected pricing/usage warmers off the request path and serve warmed usage windows.
- `crates/cli/tests/usage_account.rs`: successful `hermes usage` fetches persist a non-secret
  snapshot into the profile usage cache.
- `crates/sqlite/tests/usage_migration.rs`: one-time seed preservation/zero-skip, marker
  one-time behavior, actual-cost delta/absolute accumulation.
- `crates/sqlite/tests/usage_analytics.rs`: daily series, route attribution, auxiliary
  folding, task summary, source filtering and sessions fallback.
- `crates/cli/tests/usage_accounting.rs` / `gateway_usage.rs`: loopback provider actual
  cost persisted on session and breakdown rows; gateway cumulative totals and rate limits.
- `crates/gateway/src/api_server/dashboard/ops_tests.rs`: updated analytics payloads plus
  model folding/tool-call/capability metadata assertions.
- Existing runtime, provider, sqlite, tools, CLI model/usage/compaction and gateway suite
  tests remain green.

## Remaining gaps

- Runtime cost estimation still prices from the bundled snapshot plus served/fast tiers;
  arbitrary endpoint `/models` metadata pricing and models.dev fallback for direct
  first-party models absent from the snapshot remain `unknown` in session accounting (the
  picker/dashboard live catalog surfaces do show them).
- Live pricing catalogs are process-cached with background prewarm and a once-per-day forced
  refresh schedule; the router disk mirror and org-policy gating for Nous Portal (and a
  cross-process pricing cache mirror) are not ported. Unconfigured non-loopback providers are
  still never dialed.
- Provider actual cost capture is limited to response usage fields (`usage.cost` /
  `usage.total_cost`); OpenRouter generation reconciliation, provider cost APIs and
  plugin/profile `get_usage_cost` hooks are not ported.
- Auxiliary LLM tasks that are not ported as LLM calls (title generation, web-extract
  synthesis hooks, plugin tasks, MCP sampling, profile describer, curator review,
  kanban decomposer/specifier, memory query rewrite, `session_search` has no LLM) have no
  session usage rows; `session_search` remains deterministic DB recall with no model call.
  Vision usage covers the in-tree `vision_analyze` / `video_analyze` HTTP calls only.
- Bedrock control-plane model discovery, Vertex/Azure live `/models` pricing and
  Bedrock Mantle fast-tier request routing remain outside this slice.

## Account usage and gauges depth (slice 2)

- **Nous Portal account snapshot + usage gauges** (`crates/providers/src/usage_gauges.rs`,
  `crates/providers/src/usage_windows/nous.rs`):
  - server-owned `gauges` parsing (basis points, `all`/`top_tier` scopes, duplicate/bad
    entries dropped, implausible reset stamps hidden, binding/top-tier gauge helpers and
    Hermes words for `day`/`week`/`month`/`top_tier`); accepts JSON arrays or header strings.
  - Portal `/api/oauth/account` payload normalization into `UsageSnapshot` (`portal-account`):
    usage-window rows (`Today`, `This week`, `This month`, `Large models (monthly)` plus
    server labels for unknown ids), top-tier-used / payment-pause / keep-going lines,
    top-up credits, renewal, legacy subscription-cap gauge, dollar details and top-up URL.
  - `x-nous-credits-*` header validation (`parse_credits_headers`) and
    `apply_header_gauge` overlay raising stale portal percentages from the latest response
    without lowering them or resurrecting a pre-reset gauge; `header_gauge_snapshot` helper.
  - `BuiltinUsageFetcher` now resolves Portal credentials read-only from the profile
    `providers.nous` singleton/pool and fetches the portal account through the injectable
    `UsageJsonSource` (bounded HTTP source allows HTTPS/loopback only), with portal base URL
    from env or stored state.
- **OpenCode Go usage** (`crates/providers/src/usage_windows/fetch.rs`): percent-based
  rolling/weekly/monthly windows (`go_usage_api`) parsed from the injected JSON source,
  wired into `BuiltinUsageFetcher` and `has_account_usage`.
- **CLI** (`crates/cli/src/usage_cmd.rs`): `hermes usage --provider nous` and
  `--provider opencode-go` now fetch through the same parsers, render the stacked
  usage-window layout for portal window plans, and persist non-secret snapshots to the
  profile usage cache.

### Tests (slice 2)

- `crates/providers/src/usage_gauges.rs`, `crates/providers/src/usage_windows/nous.rs`
  unit tests (gauge parsing, portal window/legacy/degraded payloads, header contract and
  overlay).
- `crates/providers/tests/provider_usage_depth.rs`: injected JSON and loopback HTTP sources
  for Nous Portal and OpenCode Go, no-secret assertions, parser edge cases.
- `crates/cli/tests/usage_account.rs`: `hermes usage --provider nous` JSON/human/cache and
  `--provider opencode-go` loopback tests.

Remaining usage gaps: Portal org-policy gating/router disk mirror for pricing, plugin
`fetch_account_usage` hooks, Claude plan limits on DirectSDK, and Codex/Anthropic 401
credential repair retries on the interactive path.

## Pricing/org-policy depth (slice 3)

- **Nous Portal org-policy gating helpers** (`crates/providers/src/live_pricing.rs`):
  JWT `policy_present` claim parsing (profile `providers.nous` state via
  `nous_policy_present`, token-level `nous_policy_present_from_state`), allowlist filtering
  (`restrict_to_nous_policy`: preserves order, keeps `:free` siblings when the base id is allowed,
  optional rescue to sorted allowlist when curated rows are all gated and `len <= 64`), and
  `nous_policy_allowed_ids_with` which layers the policy filter over the existing 300 s-cached
  Nous `/v1/models` pricing fetch (no extra network path).
- **Router catalog disk mirror** is documented in
  [`MODEL_CATALOG_DEPTH_PARITY.md`](MODEL_CATALOG_DEPTH_PARITY.md) (shared `request_policy`
  cache surface used by pricing/catalog readers).

### Tests (slice 3)

- `live_pricing::tests::nous_policy_claim_and_allowlist_filter_preserve_free_siblings`
- `request_policy::tests::declared_vocabularies_and_router_catalog_parse_clamp` (disk mirror)

Remaining pricing depth: plugin `fetch_account_usage` hooks, Portal org-policy gate wiring into
CLI/dashboard pickers, provider cost APIs/generation reconciliation, and cross-process pricing
cache mirroring remain unported.

## Picker plan usage, org-policy gates and plugin usage hooks (slice 4)

### Picker plan-usage chrome (`crates/providers/src/model_picker_usage.rs`)

- Pure usage-window shape helpers shared by the Portal normalizer and dashboard rows:
  `UsageGauge` (used/left fractions, green/yellow/red style thresholds, 10-cell bar, percent
  formatting), `PickerUsage` (plan, gauges, paused reason, featured model order, free and
  subscription-billed row sets, credits-pay rule, `exhausted_gauge`/`blocks`, wire `to_payload`),
  `with_pricing`, `format_usage_multiplier` (`<0.1×` / `0.4×` / `3×`), `usage_chip_label`,
  `featured_first`/`split_recommended` and `decorate_plan_usage`.
- `usage_windows::nous::build_nous_credits_snapshot` now stamps the Portal snapshot's
  `plan_usage` (`kind: "usage_window"`, plan, rounded `left_fraction` gauges with style/scope/title/
  reset, featured ids, pause, `credits_pay` from `keep_going_on_credits` and purchased credits).
- `catalog_metadata::usage_summary` carries that payload through the cache. Dashboard
  `GET /api/model/options` enriches Nous rows with `usage_free_models`, `usage_multipliers`,
  `usage_basis`/`usage_basis_name` (null until the catalog basis is retained) and refreshed
  `plan_usage.subscription_model_ids` computed from raw pricing; `usage.plan_usage` and top-level
  `plan_usage` both expose the decorated payload. Rows that draw on nothing (zero-priced,
  subscription-billed, `:free`) stay listed in `usage_free_models`; subscription-billed rows stay
  excluded from Free/multiplier chips and `blocks` respects the credits-pay rule.

### Nous org-policy gates for dashboard reads and auxiliary picks

- `live_pricing::nous_policy_allowed_ids_cached_with` / `nous_policy_allowed_ids_cached` read the
  org allowlist from the process pricing cache only (no network I/O; miss/expired/no-policy fails
  open), plus the injectable `NousPolicyAllowlist` trait and default
  `CachedNousPolicyAllowlist`.
- `DashboardState` carries an injectable allowlist source (default cached-only; tests inject a
  fake). `GET /api/model/options` narrows the Nous `models`, related descriptions/pricing map
  keys and default model through `restrict_to_nous_policy(..., rescue_empty: true)`;
  `GET /api/model/recommended-default` applies the same filter before silent-default selection so
  a policy-blocked model is never suggested.
- `aux_models::aux_model_for_provider_with_policy` adds the upstream policy-aware ladder for Nous
  (fast-catalog rung narrowed before matching; blocked static/default picks dropped) with
  `aux_model_for_provider` preserving the unfiltered behavior.

### Plugin `fetch_account_usage` hooks

- `usage_windows::hooks` provides the bounded hook snapshot contract: JSON snapshot parsing
  (direct or `{"snapshot": ...}`, bounded to 32 windows/32 details, truncated labels/details,
  unknown provider mismatch ignored), `aggregate_hook_results` (first valid snapshot within 8
  results, malformed entries skipped) and the injectable async `AccountUsageHookRunner` seam.
- `PluginHost::fetch_account_usage_hook` sends the provider slug plus optional base URL/API key
  through the existing isolated `fetch_account_usage` lifecycle hook (`invoke_hook` keeps
  per-plugin error/timeout isolation and returns results in load order).
- `hermes usage` falls back to the plugin hook for providers without a built-in fetcher through
  `run_with_hook_runner`; production loads the profile plugin host on demand, tests inject a
  deterministic runner. Hook snapshots map into the same CLI snapshot/cache shape (source and
  `plan_usage` preserved) and failures report a sanitized non-secret cause.

### Tests (slice 4)

- `crates/providers/src/model_picker_usage.rs`: gauge style/bar/percent and multiplier formatting
  edges, Portal `plan_usage` payload derivation/credits/blocking, chrome decoration and featured
  ordering.
- `crates/providers/src/usage_windows/hooks.rs`: bounded snapshot parsing, aggregation bounds,
  injected async runner.
- `crates/providers/src/live_pricing.rs`: cached-only org allowlist with policy/no-policy/expired
  cache cases.
- `crates/providers/tests/provider_usage_depth.rs`: Portal snapshot carries `plan_usage`.
- `crates/providers/tests/provider_catalog.rs`: policy-aware auxiliary fast/default picks.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: injected Nous policy allowlist
  gates `/api/model/options` and `/api/model/recommended-default`; seeded Portal snapshot + live
  pricing rows expose gauges, free/subscription rows and multipliers on the Nous row.
- `crates/cli/src/usage_cmd.rs`: plugin hook fallback aggregation and sanitized failure through
  `run_with_hook_runner`/fake runner.
- `crates/tools/tests/plugins_host.rs` + `crates/tools/tests/fixtures/fake_worker.py`:
  `fetch_account_usage` hook dispatch, empty results and isolated hook errors.

### Remaining pricing/usage gaps (slice 4)

- Provider actual cost capture remains response-usage based (`usage.cost` / `usage.total_cost`);
  OpenRouter generation reconciliation, provider cost APIs and plugin/profile `get_usage_cost`
  hooks are still unported.
- Plugin `fetch_account_usage` hooks are dispatched on the `hermes usage` CLI fallback; dashboard
  background usage warming (`BuiltinUsageFetcher` / `UsageWarmer`) still covers only the built-in
  Codex/Anthropic/OpenRouter/Nous/OpenCode Go fetchers.
- Dashboard plan chrome returns null `usage_basis`/`usage_basis_name` because the live pricing
  parser/cache does not yet retain the Nous catalog top-level `usage_basis`; per-token pricing
  rows are kept alongside the plan chrome rather than removed.
- Portal org-policy gating is wired on dashboard model options/recommended-default and the
  auxiliary ladder helper; CLI interactive/JSON pickers keep their existing async HTTP allowlist
  read. Cached-only dashboard policy fails open on a cold cache.
- Cross-process pricing cache disk mirroring (advisory locks/stale TTL for live pricing catalogs),
  Claude plan limits on DirectSDK, and Codex/Anthropic 401 credential repair retries on the
  interactive path remain unported.

## Usage basis retention and plugin-hook dashboard warming (slice 5)

### Nous catalog `usage_basis` and dashboard plan chrome

- `crates/providers/src/pricing.rs` adds `UsageBasis`, `sanitize_usage_basis` and
  `sanitize_display_text` (porting `_display_text` / `_remember_usage_basis`): ECMA-48
  ANSI/OSC/C1 escape stripping, C0/DEL control cleanup with CR converted to newline, Unicode
  tag stripping (valid TR51 emoji tag sequences preserved), whitespace collapse and a 64-char
  cap with `…`. Catalog row `name` values go through the same sanitizer; a blank name falls back
  to the model id and a malformed/blank basis id drops the basis instead of keeping a stale one.
- `PricingCache` retains the catalog's optional `usage_basis` alongside its rows
  (`store_with_usage_basis` / `get_usage_basis`) so expiry (`300 s` Nous TTL) and credential
  fingerprint isolation match the row cache; replacing a catalog without a basis clears it.
  `live_pricing::parse_nous_usage_basis` reads the top-level field for Nous only, and
  `fetch_provider_pricing_with` stores it with the catalog; `peek_provider_usage_basis`,
  `nous_usage_basis_cached_with` and `nous_usage_basis_cached` expose cache-only reads.
- Dashboard `GET /api/model/options` fills `usage_basis` / `usage_basis_name` from the cached
  Nous catalog when multipliers are shown (null when absent, malformed, expired, or there are no
  multipliers). Per-token pricing rows are still kept alongside the plan chrome.

### Plugin hook fallback for account-usage warming

- `crates/providers/src/usage_windows/hooks.rs` adds `HookUsageFetcher` (blocking
  `UsageFetcher` adapter over the async `AccountUsageHookRunner`, using a private current-thread
  runtime and hopping to an OS thread when called from an async context),
  `plugin_route_credentials` (profile credentials first, then registered plugin profile base
  URL/`key_env`) and `hook_error_name` (non-secret failure token). `hermes usage` reuses the
  shared credential/error helpers.
- `UsageWarmer::with_hook_fetcher` attaches the plugin hook fallback. Built-in providers always
  use the primary `BuiltinUsageFetcher` (hook never overrides a built-in), providers without a
  built-in fetcher use the hook fallback, and hook failures count as a throttled try without
  erasing the last cached snapshot. `has_account_usage` now reports built-ins or registered
  plugin profiles; dashboard provider selection and pooled request building use it.
- Dashboard production wiring (`DashboardState::configure_refresh_warmers` +
  `crates/gateway/src/api_server/dashboard/usage_hooks.rs`) builds the warmer with
  `BuiltinUsageFetcher` plus a `HookUsageFetcher` over `ProfilePluginUsageHooks`, which loads the
  profile plugin host lazily on the background worker and dispatches through
  `PluginHost::fetch_account_usage_hook` (fail-open when discovery fails).

### Tests (slice 5)

- `crates/providers/src/pricing.rs`: display/basis sanitization (ANSI/OSC/controls/Unicode tags,
  emoji flag preservation, 64-char cap, malformed drops) and cache basis retention/expiry/
  credential isolation/clear-on-replacement.
- `crates/providers/src/live_pricing.rs`: Nous catalog stores a sanitized basis, expires it with
  the catalog TTL, clears it on a refresh without a basis, caps long names, and never retains one
  for non-Nous catalogs.
- `crates/providers/tests/provider_refresh_depth.rs`: `UsageWarmer` plugin hook fallback with
  injected runner/worker/clock, credential resolution, built-in precedence, cache persistence and
  throttled failure without storing error text/secrets.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: seeded Nous plan chrome
  exposes `usage_basis`/`usage_basis_name`; non-refresh model options warm a registered plugin
  provider through the injected hook fetcher and serve the warmed usage windows on the next read.

### Remaining pricing/usage gaps (slice 5)

- Provider actual cost capture remains response-usage based (`usage.cost` / `usage.total_cost`);
  OpenRouter generation reconciliation, provider cost APIs and plugin/profile `get_usage_cost`
  hooks are still unported.
- Dashboard `/api/model/options` still does not materialize Python plugin provider rows (see
  `crates/gateway/DASHBOARD_PARITY.md`); the warmer hook fallback is wired and tested through
  configured provider rows/registered plugin profiles.
- Portal org-policy gating is wired on dashboard model options/recommended-default and the
  auxiliary ladder helper; CLI interactive/JSON pickers keep their existing async HTTP allowlist
  read. Cached-only dashboard policy fails open on a cold cache.
- Cross-process pricing cache disk mirroring (advisory locks/stale TTL for live pricing catalogs),
  Claude plan limits on DirectSDK, and Codex/Anthropic 401 credential repair retries on the
  interactive path remain unported.

## Cross-process live pricing disk mirror and cached policy consistency (slice 6)

### Cross-process live pricing mirror (`crates/providers/src/pricing_mirror.rs`)

- Successful non-empty live pricing catalogs are persisted to
  `<profile>/cache/live_pricing_cache.json` with versioned entries keyed by the same
  endpoint-scope + credential-fingerprint identity as the process cache (never the raw API
  key). Writes are bounded (2 MiB file, 64 entries, 5,000 rows/entry), owner-only on Unix and
  serialized across processes with the sibling advisory lock
  (`pricing_mirror_lock_path` via `AuthStoreLock`); read-modify-write preserves sibling
  provider entries and prunes expired ones.
- Entries carry `stored_at`, an optional explicit TTL deadline (the 300 s Nous Portal catalog)
  and the Nous `usage_basis`. Reads enforce the explicit deadline or the 24 h stale TTL
  (`PRICING_DISK_STALE_TTL_SECONDS`); malformed/oversized/unknown-version files, credential
  mismatches, empty catalogs and dead/missing profile homes return `None` fail-open. Failed
  refreshes never overwrite a mirrored success row; `clear_catalog` removes the mirror under
  the same lock.
- `live_pricing` adds profile-aware fetch/peek seams:
  `persist_catalog_mirror`, `fetch_provider_pricing_for_profile_with`,
  `provider_pricing_for_profile`, `peek_provider_pricing_for_profile(_with)`,
  `peek_provider_usage_basis_for_profile(_with)`, `nous_usage_basis_cached_with_profile` and
  `clear_pricing_disk_mirror`. A process-cache miss reads the mirror and hydrates the process
  cache with the entry's remaining lifetime; cached failed (empty) fetches still respect their
  120 s failure TTL over stale disk rows.
- `PricingPrewarmer::prewarm_async_for_profile` / `maybe_daily_prewarm_for_profile` mirror
  refreshed catalogs for `prewarm_profile_pricing_async`, `maybe_daily_prewarm_profile_pricing`
  and dashboard background warming. CLI `hermes model --refresh` and dashboard `?refresh=1`
  clear the profile mirror before fetching; non-refresh CLI picker/JSON collection now reads
  the process cache + disk mirror for authenticated providers instead of skipping live pricing.

### Cached policy allowlist and picker consistency

- `nous_policy_allowed_ids_cached_with` hydrates the cold-process process cache from the disk
  mirror (same profile policy-token gate, credential fingerprint and expiry rules) before
  failing open; `nous_policy_allowed_ids_with` answers from the process cache or disk mirror
  without dialing unless `force_refresh` is set, and mirrors fetched catalogs. This keeps the
  dashboard cached-only policy source, `recommended-default`, CLI `hermes model --json` rows
  and the interactive `provider_models` list consistent across processes on warm disk mirrors
  while still failing open on a genuinely cold or expired cache.
- Dashboard `/api/model/options` plan-chrome `usage_basis` reads resolve through the profile
  mirror (`peek_provider_usage_basis_for_profile`) in addition to the process cache.

### Tests (slice 6)

- `crates/providers/src/pricing_mirror.rs` unit tests: round-trip rows/basis/TTL without
  secrets, concurrent cross-process-lock writers preserving sibling entries and pruning
  expired ones, corrupt/oversized/unknown-version/dead-home/empty-catalog fail-open behavior.
- `crates/providers/tests/pricing_mirror_depth.rs`: profile fetch mirror write + cold-process
  peek/hydration and credential isolation, failed-refresh preservation, Nous basis/TTL mirror,
  cached and async policy allowlist cold-process/expired/no-policy/forced-refresh edges,
  profile prewarm mirroring with fake clock and manual worker.
- `crates/cli/tests/model_cli.rs`: non-refresh `hermes model --json` reads the disk mirror for
  both policy filtering and pricing without network.
- `crates/cli/src/model_setup.rs`: interactive provider model list reads the cached policy
  allowlist from a disk mirror.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: cold-process
  `recommended-default` and `/api/model/options` use the disk mirror for Nous policy gating and
  pricing.

### Remaining pricing/usage gaps (slice 6)

- Provider actual cost capture remains response-usage based (`usage.cost` /
  `usage.total_cost`); OpenRouter generation reconciliation, provider cost APIs and
  plugin/profile `get_usage_cost` hooks are still unported.
- Dashboard `/api/model/options` still does not materialize Python plugin provider rows (see
  `crates/gateway/DASHBOARD_PARITY.md`); the warmer hook fallback is wired and tested through
  configured provider rows/registered plugin profiles.
- Claude plan limits on DirectSDK and Codex/Anthropic 401 credential repair retries on the
  interactive path remain unported, as do session account-usage provider/Nous lines and
  billing write/topup/upgrade flows bounded beyond the existing Portal RPC envelopes.
- Live pricing background prewarm dedupe remains process-local; a second process can still
  issue a duplicate advisory-locked mirror read/write, though writes no longer interleave.
  Dashboard `usage_basis`/plan chrome still requires a cached Nous catalog basis; an expired
  mirror fails open to null chrome.
