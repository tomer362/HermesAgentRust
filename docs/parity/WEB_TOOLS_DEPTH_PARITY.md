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
- `crates/tools/src/web/debug.rs`: debug manifest shape, empty-session save and log path.
- `crates/config/src/web.rs`: `extract_char_limit`/`extract_timeout` parsing/clamping/defaults and
  netmask-form CIDR parsing.

## Remaining gaps

- `WEB_TOOLS_DEBUG` reads the env var per call (upstream snapshots at import) and redacts nothing
  from call parameters (matching upstream); gateway shared-media adapters still build their own
  reqwest clients without connect-time DNS pinning (tools media/Kanban paths are pinned; target
  page fetches for web_extract happen at the configured vendor/self-hosted backend).
- Exa/Parallel SDK wording for transport/SDK-missing errors still differs from the lazy Python
  SDK paths; the REST wire shapes and normalized results match.
- Free-fast-search vs billed managed Firecrawl entitlement probing is simplified to
  token+gateway availability; full Portal account-tier probing is not ported.
- Perplexity direct/managed search `User-Agent` uses the crate version rather than the upstream
  install-stamp/git version resolver.
- xAI OAuth refresh covers the stored singleton and direct pool-row refresh; multi-row pool
  selection/round-robin mid-window recovery and token refresh from `XAI_API_KEY` (not refreshable)
  are bounded as described above.
