# Web search / extract backend depth — parity notes

Bounded extension on branch `feat/web-search-depth` from `dev/port` (`599dade`), compared with
upstream `NousResearch/hermes-agent@403e2102`: `tools/web_tools.py`,
`tools/web_tools_extract.py`, `tools/web_tools_truncate.py`, `tools/web_tools_rescue.py`,
`tools/web_result_cache.py`, `tools/website_policy.py`, `utils/url_safety.py`,
`plugins/web/{_common,keyless_mcp,firecrawl,tavily,perplexity,exa,parallel,keenable,searxng,brave_free,ddgs,xai}/*`,
and the matching upstream tests. Existing web behavior, redaction and SSRF tests are preserved.

## Implemented

### Config and truncation (`crates/config/src/web.rs`, `crates/tools/src/web/{text,cache}.rs`)

- `web.extract_char_limit` (default 15000, clamped to `[2000, 500000]`, invalid values fall back to
  the default) now feeds `web_extract` when the caller omits `char_limit` or passes `null`; an
  explicit caller budget still wins (non-numeric caller values fall back to 15000, matching
  `_effective_char_limit`).
- `web.extract_timeout` (default 120 s, non-positive disables the cap, invalid values fall back to
  120) bounds one extract dispatch. A timeout becomes per-URL
  `Extract timed out after <secs>s via <provider>` errors and is eligible for the one-shot keyless
  rescue like upstream `_fetch_with_rescue`.
- Truncated pages now store their full base64-stripped/redacted text under the profile's
  `cache/web` as `{host-slug}-{sha256(url)[:10]}.md` (capped at 2,000,000 characters with the
  upstream truncation marker) and the footer reports `Full text saved to:` plus the concrete
  `read_file path="..." offset=<line>` call for the omitted middle. With no cache directory the
  footer keeps the "could not be stored" fallback.
- `Cidr::parse` accepts dotted/netmask prefix spellings (`198.18.0.0/255.255.0.0`,
  IPv6 masks) in addition to CIDR lengths, rejecting non-contiguous masks.

### Toolset subset (`crates/tools/src/{registry,toolset_scope}.rs`, gateway/RPC/CLI labels)

- Added the upstream `search` toolset: `web_search` belongs to both `web` and `search`, so
  `--toolset search`, `Tools::new(..., &[Toolset::SEARCH], ...)`, gateway API server
  `platform_toolsets: [search]`, RPC toolset rows and dashboard rows offer only `web_search`
  while `web` keeps both tools. Disabled-toolset reconciliation keeps the subset relation.

### Interruption and cancellation (`crates/tools/src/web.rs`, `crates/tools/src/dispatcher.rs`)

- `Web::search_cancelled` / `Web::extract_cancelled` honor the live turn `CancellationToken`
  (dispatcher passes its token, including a pre-cancelled turn). Search returns
  `{"error":"Interrupted","success":false}`; extract keeps cached/refused entries and reports
  per-URL `Interrupted` for live fetches without caching. In-flight HTTP requests are aborted by
  dropping the vendor future, so hanging backends return promptly.

### Provider and keyless parity (`crates/tools/src/web/{backends,keyless,xai,managed}.rs`)

- `firecrawl_route` now applies strict capability selection first: a stored `nous` capability
  route is managed-only even when direct Firecrawl credentials also exist, matching
  `_get_firecrawl_client`.
- Extract entries carry upstream's `metadata.sourceURL` equivalent; cache writes file results
  under the requested URL the provider actually reported (`url` or source URL), never by list
  position, and record redirected final URLs. Keyless Firecrawl reports its post-redirect target
  with the requested source URL and origin status reason.
- Keyless ring cursor is seeded from the random per-process session id (round-robin spread) and
  still advances once per unpinned request; provider-tier pinning/paid exclusion is unchanged.
  Structured failover eligibility matches upstream's anchored status regex cases.
- Keyless Keenable origin errors retain the target's message
  (`HTTP <code> from origin: <message>`).
- One-shot extract rescue skips intentional website-policy refusals, preserves them verbatim,
  handles parity mismatches wholesale like `_rescue_extract`, and keeps original errors when the
  ring fails everywhere. Rescue/timeout batches are never cached.
- Perplexity requests carry the `HermesAgent/<version>` user agent on both direct and managed
  routes; xAI JSON result fields use Python `str()` semantics (`None`/`True`/numbers) and
  annotation descriptions remain character-indexed with `citations` as the last fallback.
- xAI OAuth 401 recovery is wired through the profile auth store: a first-call 401 on an OAuth
  credential force-refreshes via `hermes_providers::oauth::xai` (updating `providers.xai-oauth`, or a
  matching `credential_pool.xai-oauth` row) and retries once with the rotated bearer; `XAI_API_KEY`
  requests never retry. `Settings` carries `xai_oauth`/`profile` for this seam.
- Website policy parsing is now cached per profile for 30 seconds
  (`web::policy::Policy::load_cached`, injectable clock and malformed-config non-caching), with
  `WEB_TOOLS_DEBUG=true` debug-session logging ported (`web/debug.rs`): one JSON manifest per
  process/web instance under the profile's `logs/` with search/extract call parameters, counts,
  truncation metrics and processing steps; `Web::with_debug_log_dir` is the deterministic test seam.

### DNS/SSRF pinning and policy edges (`crates/tools/src/web/{safety,policy}.rs`, media/kanban)

- `web::safety::pinned_client_builder` installs a connect-time `reqwest::dns::Resolve` that
  resolves a hostname, validates every answer (metadata floor, private/internal range blocking,
  declared `security.fake_ip_ranges` exemptions, trusted host rule, dedupe/cap at 8) and dials the
  vetted IP while preserving the original `Host`/SNI. Rust-fetched media downloads
  (`crates/tools/src/media.rs`) and Kanban URL attachments (`crates/tools/src/kanban.rs`) use the
  pinned client; fake-DNS loopback tests cover rejection before connect and successful dialing.
- Website-policy `*.` glob rules now support `fnmatch` `[seq]`/`[!seq]` classes and ranges in
  addition to `*`/`?`. Policy-blocked redirects are not rescued; bracket rules, catch-all glob
  behavior and fail-open parsing remain unchanged.

## Tests

- `crates/tools/src/web/tests.rs`: configured char limit + caller override + stored full text
  footer/path/read_file offset and 2M cap, no-cache footer fallback, cancellation of hanging
  search/extract HTTP requests and pre-cancel, configured extract timeout + timeout=0 disable,
  policy-blocked redirect not rescued, `search` subset toolset vs `web`, debug-session manifest for
  search/extract and strict-selection errors.
- `crates/tools/src/web/backend_tests.rs`: timeout triggers keyless rescue, keyless failover
  eligibility matrix, keyless Keenable origin reason, managed Firecrawl selection over direct
  credentials, source-URL cache attribution, keyless Firecrawl redirect cache/final URL, xAI
  character-range annotations/citations fallback/Python string coercion, xAI OAuth 401 refresh/retry
  with persisted rotated tokens, env-key 401 no-retry.
- `crates/tools/src/web/safety.rs`: fake-DNS resolver validation/metadata/fake-range cases and a
  real reqwest pinned-connect test preserving `Host`.
- `crates/tools/src/web/policy.rs`: `fnmatch` character classes/ranges, profile-scoped 30s policy
  cache TTL/edit refresh and malformed-config non-caching.
- `crates/tools/src/web/debug.rs`: debug manifest shape, empty-session save, log path and
  one-shot env snapshot semantics.
- `crates/tools/src/web/entitlement.rs` + `web/backend_tests.rs`: local JWT paid/tool-pool
  claims and TTL floor, portal payload shapes/fail-closed, injectable portal probe/cache, free
  fast search vs unentitled billed Firecrawl fallback/extract, profile JWT entitlement, opaque
  token portal probe, negative probe fail-closed, guest-disabled identity hiding.
- `crates/tools/src/web/version.rs` + `web/backend_tests.rs`: install-stamp validation/precedence,
  git stable-tag + CalVer resolution, HERMES_INSTALL_ROOT stamp, direct/managed Perplexity
  `User-Agent` injected version.
- `crates/tools/src/web/backend_tests.rs`: Exa/Parallel injected SDK-missing wording, bounded
  transient 5xx retry with 401 no-retry, xAI pool round-robin rotation, failed-refresh rotation
  to the next healthy xAI OAuth pool row with dead-row persistence.
- `crates/tools/src/web/entitlement.rs`: pool OAuth row selection/priority/expiry and portal probe
  via an injected store, inference-key-only snapshot fail-closed, guest-disabled provider fallback
  to a pool OAuth row.
- `crates/gateway/src/api_server/dashboard/slice4_tests.rs` + `crates/gateway/src/buzz/tests.rs`:
  connect-time DNS rebinding rejection before connect and `allow_private` control dialing the
  vetted loopback answer while preserving `Host` for `/api/media/proxy` and Buzz attachments.
- `crates/config/src/web.rs`: `extract_char_limit`/`extract_timeout` parsing/clamping/defaults and
  netmask-form CIDR parsing.

### Depth slice 2: entitlement probing, version UA, xAI pool, SDK errors, debug snapshot

- **Managed search/extract entitlement probing** (`web/entitlement.rs`, `web/managed.rs`, `web.rs`,
  `web/keyless.rs`): billed managed Firecrawl route readiness now requires the portal account
  entitlement (`managed_nous_tools_enabled` / `tool_gateway_entitled`), while free Perplexity
  `search_type: "fast"` only needs a usable Nous identity (`resolve_free_search_gateway`). A valid
  unexpired access JWT (60s TTL floor) is read as a local claims snapshot (`paid_access` or
  `tool_access.enabled === true`); opaque/expired tokens probe `GET /api/oauth/account` with an
  injectable reqwest client, 8s timeout, 60s process cache, portal-base override and fail-closed
  errors. `Settings.nous_entitlement` is the explicit test/embed seam; `Web` resolves the profile
  snapshot before dispatch. An unentitled Nous identity still gets free fast search, never the
  billed Firecrawl fallback or managed extract. `nous.guest: false` hides anonymous guest tokens
  from both gateway probes (`managed::nous_state`), matching `guest_allowed`.
- **Perplexity User-Agent resolver** (`web/version.rs`, `web/backends.rs`): direct and managed
  Perplexity requests send `HermesAgent/<base_version>` resolved from `install-stamp.json`
  (`baseVersion`, validated `updateMechanism`/payload/commit), then live git's latest stable tag
  (with CalVer pyproject fallback), else `unknown`, matching `hermes_user_agent`. Resolution is
  cached process-wide and injectable through `Settings.user_agent_version`, stamp root, env and
  git seams.
- **xAI OAuth pool parity** (`web/managed.rs`): OAuth selection now goes through
  `credential_pool.xai-oauth` (`Pool::select`), honoring `credential_pool_strategies` (including
  `round_robin` rotation and priority order), exhausted-cooldown skips, dead rows and singleton
  seeding. A 401 refresh looks up the issuing row (`api_key_hint` semantics), forces the
  cross-process locked refresh (`refresh_credential_for_root`), writes the rotated row back to the
  pool, and on a failed refresh quarantines/benches the row and falls through to the next healthy
  pool entry (mid-window recovery). `XAI_API_KEY` remains non-refreshable and never retries.
- **Exa/Parallel lazy-SDK wording and retry edge** (`web/backends.rs`): SDK import failures can be
  injected (`Settings.exa_sdk_missing` / `parallel_sdk_missing`) and produce upstream's verbatim
  `<Vendor> SDK not installed: <detail>` failure on search and per-URL extract (after the missing
  key check). One bounded retry is applied to transient transport failures and HTTP 429/5xx
  (`Settings.sdk_retry_delay_ms`, default 250ms), while 401/4xx fail immediately; timeout wording
  stays `request timed out` under the `<Vendor> <kind> failed:` envelope.
- **`WEB_TOOLS_DEBUG` snapshot-at-import** (`web/debug.rs`, `web.rs`): the env flag is read once
  into a process `OnceLock` (not per call), matching upstream's import-time `DebugSession`;
  `with_debug_log_dir` remains the explicit test/embed override.
- **Gateway shared media pinning**: verified the shared-media follow-up's connect-time pinned
  client (`gateway::media::fetch_media` / `build_download_client` with the injectable
  `FetchPolicy.dns_lookup` seam, manual per-hop redirect validation and proxy application) is the
  path used by the Discord, Slack, Telegram, Matrix, Mattermost, Signal, Teams, WhatsApp, Google
  Chat and Slack/Discord batch adapters; those adapters never download arbitrary media through
  their own API client. `/api/media/proxy` remains host-allowlisted with its injectable fetcher
  seam.

### Depth slice 3: entitlement pool fallback and pinned host-allowlisted media

- **Nous entitlement pool/inference-key fallback** (`web/managed.rs`, `web/entitlement.rs`):
  `managed::nous_account_snapshot[_from]` mirrors `get_nous_portal_account_info`'s source
  fallback. When `providers.nous` has no usable account token (missing or a guest hidden by
  `nous.guest: false`), the newest `credential_pool.nous` row is selected by latest
  `agent_key_expires_at`, then latest `expires_at`, then lowest priority. A portal-OAuth row
  (`auth_type` starting with `oauth` or a nonblank `refresh_token`) supplies its `access_token`
  and `portal_base_url` for the local JWT snapshot or cached portal probe; an inference-key-only
  row yields an explicit `source: "inference_key"` snapshot (`logged_in: false`,
  `inference_credential_present: true`, `error: "portal_oauth_missing"`) that fails closed with no
  probe. The store value is injectable via `nous_account_snapshot_from` and the portal env/client
  via `resolve_snapshot_entitlement`.
- **Connect-time DNS pinning for dashboard `/api/media/proxy` and Buzz attachments**
  (`web/safety.rs`, `gateway/media.rs`, dashboard `managed_files_admin.rs`, `buzz.rs`):
  `safety::pinned_blocking_client_builder[_with_lookup]` adds the blocking counterpart of the
  pinned resolver; `gateway::media` exposes shared `download_client_builder`,
  `blocking_download_client_builder` and `pinned_download_client` helpers used by the shared
  adapter downloader, the dashboard proxy fetcher and Buzz. The dashboard proxy's default
  `ReqwestMediaProxyFetcher` now builds its no-redirect client through the pinned gateway builder
  with an injectable `FetchPolicy`/DNS lookup; the Buzz allowed-host NIP-94 attachment fetch uses
  `media::pinned_download_client` with the same policy seam (`with_download_policy`) instead of
  its own unpinned client.

### Depth slice 4: normalized Portal account snapshot cache and xAI peer rotation adoption

- **Normalized Portal account snapshot and identity-bound cache**
  (`crates/providers/src/nous_account.rs`, `crates/providers/src/lib.rs`): ports
  `hermes_cli/nous_account.py`'s normalized `NousPortalAccountInfo` (source, identity, org/user,
  entitlement, paid-service-access details, tool access, usage window, subscription, raw
  claims/account, error/failure, account tier, managed-tools flag) with JWT claim snapshots (60s
  TTL floor), `/api/oauth/account` payload coercion (bool/int/float/string/gauges tuple coercers,
  member spend-cap/credit numbers, legacy plan fields), `credential_pool.nous` portal-OAuth row and
  inference-key-only fallbacks, guest/welcome-trial `held_connectors_token` rules, and
  `stored_token_account_info` (60s skew, never refreshes). `get_nous_portal_account_info_with`
  probes through injectable `PortalAccountSeams` (auth store, token resolver, HTTP probe, guest
  policy, env) and `PortalAccountOptions` (force-fresh, TTL, wall/monotonic clock); fresh reads
  cache for 60s under `(portal base, sha256(token))`, successful snapshots are bound to the login
  identity (portal + JWT `sub`/`org_id`, else the token hash) so a same-account refresh stays
  readable while an account/org/portal switch or logout hides the snapshot; error snapshots are
  never cached. `cached_nous_portal_account_info[_at]` is cache-only and never raises.
- **Portal billing/entitlement copy** (`nous_account.rs`): billing/top-up URLs (org slug
  percent-encoded, blank slug falls back to `/billing?topup=open`), free-tier anonymous-tier copy
  (case/whitespace-insensitive, in-chat vs terminal), full entitlement message matrix
  (logged-out/inference-key-only, lookup-failure details, refresh hint, account_missing,
  no_usable_credits/member-spend-cap/exhausted/plan/active-subscription copy, coverage-category
  neutral nudge), `format_usage_window_block_guidance` (complete all-scope window gate, pause
  copy, keep-going/credits action rules, auto top-up nudge) and `nous_policy_notice`.
- **Picker wiring** (`crates/providers/src/model_picker_usage.rs`): `PickerUsage::from_portal_account`
  derives window-plan chrome from the normalized snapshot; `nous_picker_usage[_with]` is cache-only
  by default, reads `any_age` stale snapshots for plan shape, and with `warm` fetches once only
  when no fresh snapshot exists, forcing the fetch only for a known complete window plan.
- **xAI OAuth peer-rotation adoption** (`crates/tools/src/web/managed.rs`): a 401 refresh now
  re-reads the persisted pool row (and, for upstream `device_code` rows, the
  `providers.xai-oauth.tokens` singleton) before and after a failed refresh POST; a fresh,
  non-stale, non-expiring, non-dead/exhausted peer rotation is adopted without spending the
  refresh token or marking the row dead. The existing dead-row quarantine and
  `mark_exhausted_and_rotate` fallback to the next healthy row remain.

## Tests

- `crates/providers/tests/nous_account_depth.rs`: fresh payload normalization/cache reuse, spend
  cap coercion and copy, inference-key-only snapshot, pool OAuth JWT/force-fresh probes, JWT
  claims/TTL floor/force-fresh, cache identity binding across token refresh/account/org/portal
  switch/logout and TTL/any_age, guest/welcome-trial token selection and failed-lookup anonymous
  copy, error snapshot non-caching and lookup-error copy, full entitlement message matrix,
  billing/top-up URLs, usage-window guidance matrix, stored-token no-refresh/skew/hidden-guest
  cases, held-token skew, account identity hashing, env portal override, policy notice, and picker
  usage/warm-cache refetch behavior.
- `crates/tools/src/web/backend_tests.rs`: `xai_oauth_401_adopts_peer_rotated_pool_row_without_marking_dead`
  drives a deterministic loopback token endpoint that persists a peer rotation while answering
  the stale refresh POST with `invalid_grant`, proving the retry adopts the peer bearer and the
  row is not marked dead/exhausted.

### Depth slice 5: normalized billing usage and snapshot consumers

- **Billing usage model** (`crates/providers/src/billing_usage.rs`): ports
  `agent/billing_usage.py`'s dollar-denominated `UsageModel`/`UsageBar` from the normalized
  `NousPortalAccountInfo` snapshot (`free`/`low`/`healthy`/`depleted` status classification,
  exclusive `$5` low-balance threshold, plan/top-up bar math and clamp, non-finite degradation,
  window-plan accounts falling back to `available: false`), `format_renews` (`Jul 1, 2026`),
  grouped/2dp USD formatting and the TUI wire serializer (`usage_model_json`: display strings,
  `pct_used`, `fill_fraction`, `has_topup`).
- **Normalized credits snapshot builder** (`crates/providers/src/usage_windows/nous.rs`):
  `build_nous_credits_snapshot_from_account` builds the `/usage` snapshot from a normalized Portal
  account snapshot (window gauges, top-tier/pause/keep-going lines, top-up credits, formatted
  renewal date, org-pinned top-up URL, `PickerUsage` plan chrome, classic subscription-cap gauge
  and dollar details); the raw payload builder now normalizes through
  `info_from_account_payload` (legacy `paid_service_access_info` / top-level org fields included).
  `fetch_nous_credits_snapshot_from_profile` and `fetch_nous_portal_snapshot` resolve the Portal
  account through `get_nous_portal_account_info_with` with injected `PortalAccountSeams`/
  `PortalAccountOptions` (force-fresh account API for gauges), and CLI `hermes usage --provider
  nous` now reads that normalized snapshot path instead of its own HTTP/parser copy.
- **RPC billing/usage/subscription read routes** (`crates/rpc/src/billing_portal.rs`,
  `crates/rpc/src/server.rs`): the default `BillingBackend` is now `ProfileBillingBackend`, which
  fetches `/api/billing/state` and `/api/billing/subscription` through the injectable
  `BillingPortal` seam (`HttpBillingPortal` resolves the stored Nous bearer/portal base with a
  bounded blocking client, never refreshing tokens), parses decimal strings and role/card/cap/
  auto-reload/tier/current-subscription shapes with upstream display formatting, and attaches
  `usage` from the normalized account snapshot plus window-plan `plan_usage` from the snapshot
  cache. `usage.bars` uses the normalized account snapshot cache (reusing fresh `account_api`
  snapshots). Fail-open logged-out envelopes and the existing RPC action validation are preserved;
  the test/embed seam remains `BillingBackend`.
- **CLI status entitlement copy** (`crates/cli/src/status_probes.rs`, `status_cmd.rs`): the
  no-network `--full` Nous state resolves a local normalized account snapshot from the cache or
  a verified unexpired JWT claims snapshot and renders
  `format_nous_portal_entitlement_message` guidance when the account is not tool-gateway
  entitled (paid JWT accounts render no warning; opaque tokens keep the existing local state).
- **Dashboard model options** (`crates/gateway/src/api_server/dashboard/models_admin.rs`): the
  Nous provider row prefers `nous_picker_usage` (normalized snapshot cache, cache-only) for its
  plan chrome before falling back to the legacy usage cache.
- **xAI `manual:device_code` singleton adoption** (`crates/tools/src/web/managed.rs`): the 401
  peer-rotation adoption also reads `providers.xai-oauth.tokens` for Rust's
  `manual:device_code`-seeded xAI rows (previously only upstream `device_code`), without spending
  the single-use refresh token or marking the row dead.

## Tests (slice 5)

- `crates/providers/src/billing_usage.rs`: status classification boundaries, plan/top-up bar math,
  non-finite/logged-out/window-plan fail-open, renews formatting, USD formatting and wire JSON.
- `crates/providers/src/usage_windows/nous.rs`: normalized account window/credit builders,
  plan_usage chrome and top-up URL, logged-out/error `None`; existing raw payload tests preserved.
- `crates/providers/tests/provider_usage_depth.rs`: normalized fetch surfaces Portal error payloads.
- `crates/cli/tests/usage_account.rs`: existing loopback `hermes usage --provider nous` test now
  runs through the normalized snapshot path.
- `crates/cli/tests/status_cli.rs`: local JWT paid/unpaid Nous entitlement copy without network or
  token leakage.
- `crates/rpc/src/billing_portal.rs`: money parsing/formatting, billing/subscription payload
  parsing (roles, keep-going bool gating, cards/payment methods/caps/auto-reload, tiers/current/
  pending changes, paid-plan inference) and wire serialization.
- `crates/rpc/tests/billing_profile_depth.rs`: injected Portal/account seams for `usage.bars`
  cache reuse, `billing.state` usage + window `plan_usage`, `subscription.state`,
  subscription/usage fail-open envelopes and auth-vs-outage state errors.
- `crates/gateway/src/api_server/dashboard/models_admin_tests.rs`: dashboard Nous row plan chrome
  from a pre-populated normalized account snapshot cache without a legacy usage cache entry.
- `crates/tools/src/web/backend_tests.rs`: `xai_oauth_401_adopts_manual_device_code_singleton_rotation_without_marking_dead`.

## Remaining gaps

- Dashboard/CLI billing, usage and status surfaces are now partially wired to the normalized
  Portal snapshot cache (CLI `usage`/`status`, RPC billing/usage/subscription read routes and
  dashboard model-options plan chrome); remaining UI surfaces (dashboard `/api/portal` account
  detail, interactive `/billing topup|upgrade` flows, RPC billing write actions and
  `session.account_usage` provider/Nous lines) still use their existing builders or fail-open
  envelopes.
- Exa/Parallel are REST clients rather than lazy Python SDKs: the SDK-missing path is an injected
  error seam, and only one bounded transient retry is performed instead of the vendors' full SDK
  retry/timeout policy.
- xAI OAuth adopts peer rotations persisted in its own pool row and in the `providers.xai-oauth`
  singleton for both `device_code` and `manual:device_code` rows, and falls back to the next
  healthy pool row on failed refresh; the generic `try_refresh_matching` adopt-peer path for
  non-xAI pool providers remains outside this web slice.
- `WEB_TOOLS_DEBUG` still records call parameters verbatim (matching upstream) and the env
  snapshot is per-process first use rather than literally at module import.
- Host-allowlisted media fetches (dashboard `/api/media/proxy`, Buzz attachments and shared
  adapter media downloads) now use connect-time DNS pinning; adapter API clients for fixed vendor
  endpoints (and remote sandbox fetches such as SSH/Modal) remain outside this pinning slice.
