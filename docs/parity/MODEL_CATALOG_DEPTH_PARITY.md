# Model catalog, metadata, pricing and assignment depth

Upstream source: pinned `403e2102` checkout of `NousResearch/hermes-agent`:
`agent/models_dev.py`, `agent/model_metadata.py`, `hermes_cli/models.py`,
`hermes_cli/models_pricing.py`, `hermes_cli/model_cost_guard.py`,
`hermes_cli/model_data_policy_guard.py`, `hermes_cli/model_catalog.py`,
`hermes_cli/model_assignment.py`, `hermes_cli/moa_config.py`,
`hermes_cli/inventory.py`, `hermes_cli/model_picker_usage.py`,
`hermes_cli/web_routers/models.py`, `hermes_cli/web_server_config.py`,
`agent/account_usage_cache.py` and `agent/credential_pool_model_cooldowns.py`.

This port adds a bounded, deterministic extension over the existing provider catalog,
capability/context tables and dashboard model routes. No existing provider routing,
credential resolution, auth gating, dashboard session routes or public path gate was
changed.

## What works

### models.dev registry and cache (`crates/providers/src/models_dev.rs`)

- Parses models.dev provider/model entries into `ModelInfo`, `ProviderInfo` and
  `ModelCapabilitiesInfo` (reasoning/tools/vision/PDF/audio modalities, context/output/input
  limits, input/output/cache pricing, release date, knowledge cutoff, status, open weights,
  interleaved reasoning, `format_capabilities`).
- Injectable `ModelsDevSource`: `FixtureModelsDevSource`, `LocalFileModelsDevSource` and
  HTTPS/loopback-HTTP `HttpModelsDevSource` (no redirects, credential-free URL validation,
  bounded body/timeout). `source_for_url` treats non-HTTP config values as local paths.
- Disk cache `<profile>/models_dev_cache.json` (owner-only atomic writes, file-mtime anchored to
  the injected/request clock) with the upstream 4 h TTL and 5 min failed-fetch backoff; stale
  cache is served when no source is configured or a refresh fails. A corrupt/empty cache is
  quarantined to `<profile>/models_dev_cache.json.corrupt` and its ETag sidecar is dropped.
- ETag conditional GET: `HttpModelsDevSource` sends `If-None-Match` from
  `<profile>/models_dev_cache.etag` only while a servable cache exists, handles `304 Not
  Modified` (re-confirms freshness by advancing the cache timestamp without a body), commits a
  new body + ETag sidecar together, and clears the sidecar when a response has no ETag. The
  sidecar is never sent without a cache; a stray `304` drops it and arms the backoff.
- Injectable background SWR seam: `BackgroundWorker` / `ThreadWorker` in
  `crates/providers/src/background.rs` plus `Clock`; `load_models_dev_swr` /
  `load_models_dev_from_config_swr` serve stale disk data immediately and start one deduped
  `models-dev-refresh` worker (suppressed by the failure backoff) that runs a conditional GET.
  Cold caches still block once; `force_refresh` bypasses the cache and backoff. Hot/read paths
  (`/api/model/info`, `/api/model/options`, `hermes model`, insights) use the config-aware SWR
  wrapper; an unset `models_dev.url` remains cache-only (default remote URL is never dialed
  implicitly by read paths; a configured mirror/local fixture refreshes via SWR and explicit
  `?refresh=1` / `--refresh` still force-fetches).
- Hermes→models.dev provider mapping (including `openrouter`, `openai-api`, `gemini`,
  `xai-oauth`, etc.) plus custom `providers.<name>.catalog_provider` / legacy
  `custom_providers[].catalog_provider` aliases.
- Model lookup: exact, case-insensitive, `:cloud` / `-cloud` suffix fallback and OpenRouter
  routing variants (`:nitro`, `:floor`, `:exacto`, `:online`) as a last resort.
- Provider list helpers: `list_provider_models`, `list_agentic_models` (noise/hidden
  filtering) and `merge_provider_catalog` honoring `MODELS_DEV_PREFERRED`; other providers
  remain curated-only.
- `model_overrides` canonical schema (`context_window`, `supports_tools`,
  `supports_vision`, `supports_reasoning`, `model_family`): explicit provider+model patches
  win; `_default` fills gaps only on catalog misses, matching upstream semantics.
- `lookup_context` resolves override → catalog (skipping zero/unknown) → builtin metadata →
  default override.

### Catalog manifest source/cache (`crates/providers/src/catalog_manifest.rs`)

- Injectable `CatalogManifestSource` (`FixtureManifestSource`, `LocalFileManifestSource`,
  `HttpManifestSource`) over the existing manifest cache primitives in `live_catalog.rs`.
- TTL/stale-while-offline disk cache, failure backoff, v1 manifest validation, provider
  `(id, description)` rows, `default: true` selection and a `model_catalog.enabled/url`
  config loader. Default remote URL is never dialed implicitly by read paths; a configured
  local/override URL can be refreshed explicitly.
- Manifest TTL config (`ttl_minutes`, legacy `ttl_hours` only while minutes is default) and
  `refresh_interval_seconds`; manifest writes stamp mtime from the injected clock.
- Stale-while-revalidate: `load_manifest_swr` / `load_manifest_from_config_swr` serve the stale
  disk manifest immediately and spawn one deduped `model-catalog-swr` worker (per cache file,
  suppressed during failure backoff); cold caches still block once. The gateway catalog watcher
  (`api_server::spawn_catalog_refresh_watcher`) force-refreshes configured catalog overrides on
  the configured TTL cadence and triggers the daily pricing prewarm schedule.
- Provider-model persistence consistency: `live_catalog` cache updates (`store_cache_entry`,
  `clear_provider_models_cache`, save/load) serialize through a shared lock so concurrent
  discovery workers cannot drop each other's provider rows.

### Pricing and selection guards (`crates/providers/src/pricing.rs`)

- OpenRouter/AI Gateway pricing payload parsing (`prompt`/`completion` or `input`/`output`,
  cache read/write, `original` sale chrome, `billing_mode`, `usage_multiplier`, `isFree`).
- Per-token ↔ per-Mtok formatting (`$3.00`, sub-cent precision, `free`, `?`), sale discount
  and `—100%` chrome, dashboard pricing rows.
- models.dev cost conversion into per-token entries and formatted `{model: {input, output,
  cache, free, ...}}` maps.
- In-memory `PricingCache` keyed by endpoint root + non-secret SHA-256 credential
  fingerprint, failed-fetch TTL (120 s), authenticated-preferred `peek`, clear, and an
  injectable `fetch_with` callback seam (no network in this module).
- Expensive-model confirmation (input > $20/M or output > $100/M, GPT-5.5 Pro confusion) and
  Meta contributor data-training warning, combined into one selection warning.

### Metadata/capability/pricing/context/alias enrichment

- `catalog_metadata` composes per-row `capabilities`, `model_metadata`, `provider_metadata`,
  `pricing`, `credential_pool`, `limit`, `usage`, `models_dev_id` and custom `aliases`.
- `catalog` adds `MODEL_ALIASES`, `resolve_static_model_alias`, direct `model_aliases` /
  `model.aliases` parsing and `provider_aliases_for`; `model_normalize` behavior is unchanged.
- `/api/model/info` now resolves `auto_context_length` (models.dev/overrides → endpoint-scoped
  → Bedrock/Codex fallback → family table → 256K) and models.dev/builtin/override capability
  fields with the upstream six-field shape.

### Credential pools, quota limits and usage windows

- `pool::Pool::limit_state` reproduces account-vs-model cooldown states: every live entry
  benched credential-wide → `{scope: "account", resets_at}`; otherwise models whose every
  usable credential has an active model cooldown → `{scope: "models", models: {...}}`.
  Entitlement benches are excluded from reset windows.
- Read-only non-secret `credential_pool` summaries expose strategy, counts, entry state
  (`ok|exhausted|dead`), request counts, cooldown timestamps and model cooldowns; tokens are
  never serialized.
- `usage_windows` reads/writes `<profile>/cache/account_usage.json` (snapshot shape matches
  `hermes usage --json`, with optional `providers.<name>.accounts`), enforces the 15 min
  staleness bound, parses epoch/ISO timestamps and derives non-secret account identities
  (`fp:<sha256[:16]>`, Codex JWT `codex:<account>:<sub>`). Cache read-modify-write is locked so
  concurrent warmers/fetches do not drop snapshots; account-only provider blocks do not
  fabricate an empty provider-wide snapshot.
- Background usage warming (`crates/providers/src/usage_windows/{warm,fetch}.rs`): injectable
  `UsageFetcher` plus `UsageWarmer` with `Clock` and `BackgroundWorker` seams. Provider-wide
  refreshes claim one background worker per provider (`hermes-account-usage-refresh`, throttled
  120 s for successes/failures, deduped in flight); per-credential pool refreshes run one worker
  that fetches entries serially read-only and store only each account's identity slot (never the
  provider-wide gauge). Late/older fetches cannot overwrite a fresher slot. The built-in
  `BuiltinUsageFetcher` resolves profile credentials read-only and parses Codex/Anthropic/
  OpenRouter payloads through an injectable blocking `UsageJsonSource`
  (`HttpUsageJsonSource`: HTTPS/loopback HTTP only, no redirects, timeout). `UsageWarmer` can
  attach a `HookUsageFetcher` plugin/profile fallback (built-ins keep precedence);
  `has_account_usage` recognizes built-ins or registered plugin profiles.
- Dashboard `/api/model/options` non-refresh reads trigger the background pricing prewarm and
  usage refresh (providers with account-usage support plus pooled per-account requests) through
  `DashboardState` warmers (production default wired in `GatewayState::from_environment`, tests
  inject deterministic `ManualWorker`/fake-source warmers). `hermes usage` also persists its
  successful fetch into the profile cache so pickers see it without another network call.
- Model options attach `usage.windows` for single-account providers and per-account
  `usage.accounts` rows (state `ready|limited|unknown|unavailable`, resets_at from live
  cooldown or latest exhausted account-scoped window) for multi-entry pools. A dead
  credential stays visible as `unavailable`; model-scoped window exhaustion never marks the
  whole account limited.

### Dashboard model routes (`crates/gateway/src/api_server/dashboard/models_admin.rs`)

- `GET /api/model/info` (public, as upstream): offline context + capabilities.
- `GET /api/model/options` (also `/api/providers`, `/api/models`, and the API-key
  `/api/model/options`): provider rows now include models.dev merge for preferred providers,
  manifest-curated OpenRouter/Nous rows when no static catalog exists, metadata/pricing/
  capability maps, credential-pool/limit/usage summaries and custom aliases. `?refresh=1`
  refreshes configured models.dev/model-catalog sources (never the default remote URL
  implicitly).
- `GET /api/model/recommended-default`: uses the merged cache-aware catalog.
- `GET /api/model/auxiliary`: main `{provider, model}` plus the 11 canonical upstream
  auxiliary slots (`vision`, `compression`, `approval`, `mcp`, `title_generation`, `review`,
  `voice_chat`, `triage_specifier`, `kanban_decomposer`, `profile_describer`, `curator`)
  with provider/model/base_url/reasoning_effort/local_endpoint.
- `POST /api/model/set`: main scope preserved (comment-preserving writes, scalar-model
  promotion, base_url unset/set, `stale_aux` + `gateway_tools` response fields) and now
  rejects unconfirmed expensive/data-training choices unless `confirm_expensive_model`.
  Auxiliary scope validates provider/model/base_url, supports single or all slots,
  `reasoning_effort` (level or explicit clear), route-change credential pointer cleanup,
  rejects unknown tasks, never accepts literal `api_key`, and supports
  `task: "__reset__"` resetting slots to `auto`/empty.
- `GET/PUT /api/model/moa`: normalized named/legacy preset config with reject-don't-repair
  validation (incomplete slots, recursive `moa` provider → 422), write-time preservation of
  `privacy_filter`, unknown top-level MoA settings and surviving preset metadata, legacy
  flat update name/active preservation, flat compatibility fields and authoritative named
  preset deletion. Persistence uses `document::set_text` under the shared profile write lock.
- Per-session model assignment remains the existing `POST /api/sessions/{id}/model`
  (`browser_model_lock` persisted in `session_metadata.model_config`), unchanged and covered
  by existing tests.

### Dashboard model/provider administration depth (this slice)

- **`/api/analytics/models` + folding consistency** (`crates/sqlite/src/usage_analytics.rs`,
  `crates/gateway/src/api_server/dashboard/insights.rs`): model cards now resolve the six-field
  models.dev capability object from the profile's cached registry/config (or `{}` when unknown),
  carry `tool_calls` attributed from session metadata by `(model, provider)` with a by-model
  fallback, fold auxiliary rows into matching `(model, billing_provider)` cards (aux-only models
  keep their own row), fold zero-usage session-only rows into the single accounted provider pair,
  and sort deterministically by token volume. `totals.distinct_models` counts distinct model
  names across the merged card set (same for `/api/analytics/usage`), and both routes share the
  same `usage_analytics_report` folding.
- **Provider OAuth/token status routes** (`dashboard/providers_admin.rs`): `GET
  /api/providers/oauth` lists the curated OAuth/account cards with non-secret status
  (`token_preview` truncated to the last six characters/JWT tail, `logged_in`, source/label,
  expiry, refresh flag; pool/stored auth-store status; env-var guard), `DELETE
  /api/providers/oauth/{id}` clears stored provider auth (Anthropic removes only Hermes-minted
  OAuth pool rows, preserving API-key and Claude Code rows; external/inherited/env logins refuse
  with hints), and `POST .../{id}/start` + `GET .../{id}/poll/{session_id}` + `DELETE
  .../sessions/{session_id}` run bounded in-memory device-code sessions through an injectable
  `ProviderOAuthFlow` seam (`DashboardState::set_oauth_driver`). The default driver implements
  the Nous Portal device-code request/one-shot poll and persists the credential; tests inject a
  deterministic fake flow. `submit` refuses (no in-dashboard PKCE minting) and the Nous handoff
  read reports no handoff.
- **Custom-provider CRUD/validation/normalization** (`dashboard/custom_providers_admin.rs`):
  `GET/POST /api/providers/custom-endpoints`, `POST .../{id}/activate`, `DELETE .../{id}`,
  `POST .../validate` and `POST /api/providers/validate`. List rows cover `providers:` entries
  (including dotted/colon keys), legacy `custom_providers:` rows and bare direct-config custom
  routes with normalized `api_mode` (`transport` alias), models/default, key display (never a
  literal secret), current marking and source. Upsert validates name/base URL/model/api mode/
  context length/models/details/API key, resolves exact stored keys before slug fallback,
  promotes legacy rows, merges model maps with `canonical_model`/`reasoning_effort` alias
  metadata and `agent.reasoning_overrides`, keeps literal API keys out of `config.yaml` by
  writing `.env` behind `key_env`, supports blank-key clear (removing the variable only when no
  other block reads it), refuses origin moves without a replacement key, and writes through the
  comment-preserving editor under the profile write lock. Validate probes loopback/HTTP
  `/models` then the selected transport route (`chat_completions`/`codex_responses`/
  `anthropic_messages`) and returns `model_details`; `/api/providers/validate` probes local
  endpoints and the known credential endpoints.
- **`POST /api/model/set` main switch normalization + catalog probing** (`models_admin.rs`):
  main assignments resolve declared custom providers first (filling `base_url`), keep explicit
  bare `custom`/`local` submitted URLs verbatim, keep unresolved `custom:*` model ids verbatim,
  map unknown vendor-prefixed slugs onto the current aggregator (or OpenRouter only when its
  credential exists), normalize model ids through `model_normalize`, reject cloud whitespace ids
  and generation-only models, and validate against the merged provider catalog. The injectable
  `ModelListingProbe` seam (`DashboardState::set_model_listing_probe`, default
  `HttpModelListingProbe`) runs for loopback/config-resolved endpoints and tests; cached live
  rows are revalidated too and an unlisted live model returns 400 while static/cache fallbacks
  accept. `live_catalog::catalog_credentials` now resolves profile `.env` layers and prefers a
  pooled credential's recorded base URL.
- **Dynamic plugin auxiliary tasks** (`crates/tools/src/plugins/{worker_entry.py,host.rs}`,
  `models_admin.rs`): the external worker bridge accepts
  `ctx.register_auxiliary_task(key, display_name, description, defaults, inherit_from)`, the host
  validates registrations through `hermes_config::auxiliary_task::build_plugin_auxiliary_task`
  (reserved/duplicate keys rejected as diagnostics, bad bases degrade) and exposes
  `auxiliary_task_registrations()`. With `plugins.isolation: host` and enabled plugins,
  `GET /api/model/auxiliary` appends plugin rows (`label`, `hint`, `plugin`, `inherit_from`,
  resolved `effective` route for inheriting rows); `POST /api/model/set` auxiliary assignment,
  broadcast, `__reset__` and main-switch `stale_aux` include plugin task keys. Discovery is
  fail-soft and in-process/no-plugin profiles keep the built-in 11-slot behavior.
- **Per-session reasoning/service-tier passthrough** (`crates/gateway/src/api_server/sessions.rs`):
  `POST /api/sessions/{id}/model` and confirmed chat locks now normalize top-level
  `reasoning_effort`/`reasoning`/`service_tier`/`fast` fallbacks into the persisted
  `browser_model_lock.model_options` map, so later turns that omit route/options still receive
  the locked effort and tier; existing nested `model_options` behavior is unchanged.

### Live provider probe seam (`crates/providers/src/live_catalog.rs`)

- `ModelListingProbe` trait + `HttpModelListingProbe`; `provider_model_ids_with_probe`
  accepts deterministic fixture/loopback probes. Existing `provider_model_ids` delegates to
  it. Static/fallback catalog results merge cached models.dev rows for preferred providers
  without network I/O. Existing LM Studio/Ollama request-time capability probe traits in
  `probes.rs` are unchanged.

### CLI

- `hermes model --json` rows are enriched with the same `provider_metadata`,
  `models_dev_id`, `capabilities`, `model_metadata`, `pricing`, `usage`,
  `credential_pool` and `limit` summaries.
- `hermes model` human output prints the current model's context window, capability summary
  and input/output per-Mtok pricing when cached metadata knows it; the interactive model menu
  prints the same cached pricing columns (plus Nous sale chrome) per model row.
- `hermes model --refresh` clears provider/manifest caches and refreshes configured
  models.dev/model-catalog sources when their config URLs are overrides (local fixture or
  custom URL); default remote URLs stay offline unless explicitly configured.
- `hermes moa list/delete` and `hermes config` behavior is unchanged.

## Deterministic tests

- `crates/providers/tests/model_catalog_depth.rs`: fixture/local-source cache TTL/stale/
  backoff, metadata/overrides/pricing/aliases, preferred merge, manifest cache/defaults,
  credential-pool limit state (account/models/entitlement), single/multi-account usage
  summaries and no-secret assertions.
- `crates/providers/tests/provider_refresh_depth.rs`: scripted loopback HTTP models.dev ETag
  conditional GET (200/If-None-Match/304/rotation/500 backoff), corrupt cache quarantine and
  ETag sidecar cleanup, manifest SWR dedupe/backoff/config TTL, pricing prewarm single-flight/
  endpoint rotation/daily forced schedule/failure TTL, usage warmer fake fetch/fake clock
  provider+account persistence/throttle/failure retry/pooled requests, and built-in
  Codex/Anthropic/OpenRouter payload parsing through an injected JSON source. Uses
  `ManualWorker`/`FakeClock`; no sleeps or external network.
- `crates/providers/src/pricing.rs`, `models_dev` consumers, `catalog.rs` and
  `crates/providers/src/live_catalog/tests.rs`: formatting/sale/guard, probe seam cache and
  refresh behavior.
- `crates/config/src/moa.rs`: normalization, validation, fanout coercion and merged-profile
  preset preservation.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: loopback dashboard tests
  for model info/options metadata, pool/limit/usage, auxiliary assignment/reset validation,
  MoA GET/PUT validation/preservation, expensive/data-training confirmations, OAuth status/
  disconnect/injected fake device flow, custom-endpoint CRUD/validation/origin-move/loopback
  transport probes, main-switch normalization/catalog probing with a fake `ModelListingProbe`,
  dynamic plugin auxiliary tasks through a real host-isolation worker plugin, and injected
  pricing/usage warmer seams on non-refresh model-options reads.
- `crates/gateway/src/api_server/dashboard/ops_tests.rs`: `/api/analytics/models` folding,
  aux-only rows, tool-call attribution, capability metadata and distinct-model totals.
- `crates/gateway/src/api_server/dashboard/chat_runtime_tests.rs`: top-level reasoning/service
  tier lock persistence and reuse on later turns.
- `crates/tools/tests/plugins_host.rs`: worker `register_auxiliary_task` metadata, inheritance
  base, defaults and reserved-key diagnostic.
- `crates/cli/tests/model_cli.rs` / `usage_account.rs`: cached catalog/pricing/capability
  display in JSON and human output; successful `hermes usage` fetches persist to the profile
  usage cache.
- Existing provider/dashboard/CLI tests were kept green; no test uses sleeps or external
  network.

## Remaining gaps

- models.dev SWR/ETag refresh is active for explicitly configured mirrors/local fixtures and
  explicit refreshes; the unset default remote URL stays cache-only by design (no implicit
  background network dial from hot paths). Cross-process concurrent cache writers are
  last-writer-wins (atomic rename, no advisory file lock); the in-flight dedupe/backoff maps are
  process-local.
- Live pricing `/v1/models` fetchers (OpenRouter/Nous Portal/AI Gateway/Novita/Kilocode/
  DeepInfra) are wired on explicit refresh/loopback and background prewarm through
  `crates/providers/src/live_pricing.rs` and layered over models.dev rows; the Router catalog
  disk mirror is seeded/read from live listings (no HTTP background warmer on a stale mirror) and
  Nous Portal org-policy gating is wired on dashboard model options/recommended-default and the
  auxiliary ladder helper (cached allowlist only on hot reads). See
  [`MODEL_PRICING_USAGE_DEPTH_PARITY.md`](MODEL_PRICING_USAGE_DEPTH_PARITY.md).
- Account usage windows are warmed in the background and persisted to the profile cache;
  plugin `fetch_account_usage` hooks are wired on the `hermes usage` CLI fallback and as the
  dashboard `UsageWarmer` fallback for providers without built-in fetchers (`HookUsageFetcher`,
  see [`MODEL_PRICING_USAGE_DEPTH_PARITY.md`](MODEL_PRICING_USAGE_DEPTH_PARITY.md)); dashboard
  Python plugin provider rows remain unported. Codex/Anthropic 401 credential repair retries on
  the interactive path remain unported; portal/Nous usage gauges are ported.
- Plugin auxiliary task discovery is bounded to `plugins.isolation: host` with enabled plugins
  (the external Python worker); `in_process` profiles do not execute Python registrations and
  keep the built-in slots. MoA interactive CLI `configure`, `save_traces`/trace runtime and
  `privacy_filter` runtime behavior remain outside this module.
- Per-session locks persist reasoning/service-tier options, but live-session provider hot-swap
  side effects and transport support beyond chat-completions/codex-responses remain runtime
  boundaries.
- Provider OAuth routes implement the curated catalog and Nous device-code flow only; xAI /
  MiniMax / Codex start routes return guidance to the CLI, PKCE submit and the Nous guest
  handoff poller remain unported, and `?profile=` sibling scoping is not added. Custom endpoint
  live validation soft-accepts an unlisted model on a reachable custom `/models` list, bare
  custom URL assignments do not auto-register a named endpoint row, and live `/api/model/set`
  probing runs for loopback/config-resolved endpoints or injected probes by default rather
  than dialing arbitrary cloud hosts. `/api/analytics/models` still has no `?profile=` sibling
  scope.

## Live model fetch and descriptor depth (slice 2)

- **Anthropic paginated model listing** (`crates/providers/src/live_catalog.rs`): follows
  `has_more`/`last_id` cursors for up to 12 pages with `x-api-key` and
  `anthropic-version: 2023-06-01`, deduping ids across pages.
- **Provider-specific catalog fetches**:
  - CommandCode/CommandCode Anthropic honor a custom `base_url` (`{base}/models`) and use
    the public unauthenticated listing; Anthropic-family rows are filtered for
    `commandcode-anthropic`.
  - Meta AI drops `muse-image-*` / `muse-voice-*` rows.
  - Kimi Coding uses `{base}/v1/models` on the confirmed `https://api.kimi.com/coding`
    surface and keeps `k3` only there; other endpoints filter `k3` out.
  - Router's live listing also seeds the Responses reasoning-effort cache
    (`request_policy::seed_router_efforts`).
- **Provider descriptors** (`crates/providers/src/provider_data.rs`): added
  `base_url_env_var`, `registry_after`, `replays_tool_call_signatures` and `strict_client`
  fields with the upstream values for the native/Gemini/Solstice/Azure/Bedrock rows.

### Tests (slice 2)

- `crates/providers/src/live_catalog/tests.rs`: endpoint overrides (CommandCode custom base,
  Kimi coding), provider filters, Anthropic cursor pagination with header assertions, and
  Router effort seeding over loopback HTTP.
- `crates/providers/tests/provider_catalog.rs`: descriptor field assertions.

Remaining live-catalog gaps: models.dev SWR default-host implicit refresh policy, cross-
process cache write locking, Router disk mirror/background warmer, Bedrock control-plane
model discovery, and Vertex/Azure live `/models` discovery.

## Router catalog disk mirror (slice 3)

- **Router efforts disk mirror** (`crates/providers/src/request_policy.rs`):
  `seed_router_efforts` writes `<active_profile>/cache/router_catalog.json` and
  `seed_router_efforts_for_profile(profile_root, payload)` writes an explicit profile's mirror in
  `{ts, efforts}` shape (`router_catalog_disk_path`, `load_router_catalog_disk`); a cold process
  reads the mirror once per active profile root in `router_supported_efforts` (bounded 1 MiB read,
  unknown/bare entries filtered; 24 h stale-read TTL constant). Malformed or empty mirrors and
  dead/missing profile homes are skipped without recreating directories.
- **Nous Portal org-policy helpers** (`crates/providers/src/live_pricing.rs`):
  `nous_policy_present_from_state` / `nous_policy_present` decode the `policy_present` JWT claim
  (bool or `"true"`/`"false"`; unknown stays `None`), `restrict_to_nous_policy` filters model ids
  by the allowlist preserving `:free` siblings and optional empty-rescue (`<= 64` ids), and
  `nous_policy_allowed_ids_with` fetches/caches the portal catalog under the same
  endpoint/credential scope and returns the allowed id set only when the policy claim is present.

### Tests (slice 3)

- `request_policy::tests::declared_vocabularies_and_router_catalog_parse_clamp` covers the disk
  mirror write/read and dead-home skip.
- `live_pricing::tests::nous_policy_claim_and_allowlist_filter_preserve_free_siblings`.

Remaining router/policy gaps: the Router HTTP background warmer on a stale mirror and picker wiring
for `restrict_to_nous_policy` remain unported; the mirror is rewritten by the explicit live
`/v1/models` listing only.

## Cross-process cache locking and Nous policy picker wiring (slice 4)

- **Cross-process cache write locks** (`crates/providers/src/models_dev.rs`,
  `crates/providers/src/live_catalog.rs`): models.dev cache/ETag writes,
  corrupt-cache quarantine, 304 freshness touches and cache clears take the
  shared sibling `<cache>.lock` advisory lock (`auth_store::AuthStoreLock`), and
  the provider-model cache `save`/`store_cache_entry`/`clear` paths lock
  `provider_models_cache.json` across processes in addition to the existing
  process-local mutex. Concurrent cache writers can no longer interleave a
  body with its ETag sidecar or drop each other's provider rows.
- **Picker `restrict_to_nous_policy` wiring**
  (`crates/providers/src/live_pricing.rs`, `crates/cli/src/model_setup.rs`,
  `crates/cli/src/model_cmd.rs`): `nous_policy_allowed_ids(profile_root)` is the
  default HTTP/process-cache wrapper over `nous_policy_allowed_ids_with`
  (returns `None` immediately unless the stored token carries
  `policy_present: true`). The interactive `hermes model` provider model list
  and the non-interactive `hermes model --json` row collection narrow Nous
  models through `restrict_to_nous_policy(..., rescue_empty: true)`.

### Tests (slice 4)

- `crates/providers/tests/provider_refresh_depth.rs`:
  `cache_writers_serialize_on_cross_process_lock_files` (concurrent provider
  cache rows, lock-file presence for provider and models.dev caches, ETag
  round-trip)

Remaining catalog gaps (slice 4): the Router HTTP background warmer on a stale
disk mirror remains unported (the mirror is still rewritten by the explicit
live `/v1/models` listing only); models.dev's unset default remote URL stays
cache-only on hot paths; Bedrock control-plane model discovery and
Vertex/Azure live `/models` discovery remain unported; cross-process
models.dev fetch dedupe remains process-local.

## Live pricing cache disk mirror (slice 6)

- `crates/providers/src/pricing_mirror.rs` + `crates/providers/src/live_pricing.rs` add a
  profile-scoped `<profile>/cache/live_pricing_cache.json` mirror for successful live pricing
  catalogs and Nous `usage_basis` (advisory sibling lock, 24 h stale TTL, explicit 300 s Nous
  TTL, bounded file/entries/rows, credential-fingerprint keys, fail-open malformed reads).
  CLI/dashboard/background prewarm writes and cached-only policy/usage-basis reads fall back
  across processes; see
  [`MODEL_PRICING_USAGE_DEPTH_PARITY.md`](MODEL_PRICING_USAGE_DEPTH_PARITY.md) slice 6.
- Remaining catalog gaps: Router HTTP background warmer on a stale mirror, Bedrock
  control-plane model discovery and Vertex/Azure live `/models` discovery remain unported;
  models.dev's unset default remote URL stays cache-only on hot paths and cross-process
  models.dev fetch dedupe remains process-local.
