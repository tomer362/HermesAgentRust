# Provider auth completion — parity notes

Upstream reference: pinned checkout `403e2102` (`hermes_cli/auth_nous.py`,
`hermes_cli/auth_codex.py`, `hermes_cli/auth_commands.py`, `hermes_cli/auth.py`,
`agent/credential_pool.py`, `agent/credential_sources.py`, `agent/anthropic_credentials.py`).

This change completes the stored-login half of provider auth on top of the existing pool,
device-code, PKCE and refresh foundation. It adds no new network endpoints and keeps all tests on
loopback servers or temp credential stores.

## Implemented

### Nous Portal singleton and shared store

- `crates/providers/src/oauth/nous.rs`:
  - per-profile `providers.nous` singleton persistence on device-code login and shared import,
    with `access_token`, `refresh_token`, `portal_base_url`, `inference_base_url`, `client_id`,
    `scope`, `token_type`, `obtained_at`, `expires_at`, `expires_in`, `label`,
    `grant_obtained_at`, and the Portal `refresh_expires_at` horizon (`refresh_token_expires_in`,
    bounded to 10 years; invalid/absent values ignored).
  - cross-profile shared store at `<state-root>/shared/nous_auth.json` or
    `HERMES_SHARED_AUTH_DIR/nous_auth.json`; owner-only atomic writes; volatile `agent_key` and
    profile labels are excluded. Renewals keep another identity under `renewal`, never roll a
    same-identity copy back to an older issue timestamp, and preserve the grant-approval timestamp
    across rotations.
  - `hermes auth add nous` checks the shared store first: a non-guest, non-expiring grant asks
    `Import these credentials? [Y/n]:` (EOF/default imports) and rehydrates via a forced refresh;
    a terminal refresh clears the shared store; a transient failure falls back to the normal
    device-code login.
  - `auth refresh nous` (and pool leases on requests) write rotated tokens back to the singleton
    and shared store. Terminal refresh refusal clears the shared store, strips token material
    from `providers.nous`, records `last_auth_error`, marks the pool row `dead`, and `auth logout
    nous` removes both stores.
  - `hermes auth add nous --client-id/--scope` and the existing `--portal-url/--inference-url/
    --timeout/--no-browser` flags now reach the device-code request and persisted state.
  - `hermes auth status nous` prints a `grant expires: ... (device-code grant, approved ...) —
    re-login soon ...` warning when the grant is within three days of (or past) its deadline.
  - `oauth::stored_credential` / `stored_base_url` reconstruct refreshable credentials from the
    singleton, and `nous::import_shared_credential` is reusable outside the CLI.

### Codex OAuth + Codex CLI import/self-heal

- `crates/providers/src/oauth/codex.rs`:
  - `import_cli_tokens_from` / `import_cli_tokens` read `$CODEX_HOME/auth.json` (or
    `HERMES_CODEX_CLI_AUTH_PATH`, `~/.codex/auth.json`), require both tokens, and skip an already
    expired access token.
  - `auth add openai-codex --from-cli` imports that login into the pool
    (`source: manual:codex_cli`) and writes `providers.openai-codex` (`tokens`, `last_refresh`,
    `auth_mode`, `label`), activating the provider when unset.
  - `providers.openai-codex` persistence/update helpers plus
    `codex::credential_from_state` for pool-miss routing and Codex `refresh_credential_for_root`
    write-through when the stored singleton still holds the previous pair.
  - terminal refresh failures adopt an unexpired Codex CLI login when
    `auth.adopt_external_logins` (default true) is enabled and the CLI token's
    `(chatgpt_account_id, chatgpt_user_id|sub)` principal matches the refused credential; another
    workspace/member is refused and leaves the credential untouched. 429 quota responses remain
    non-terminal and are never treated as re-login errors.

### Other provider write-through and ambient status

- xAI (`providers.xai-oauth`) and MiniMax (`providers.minimax-oauth`) refresh updates now rewrite
  their flat singletons when the stored token matches the refreshed credential; terminal refusals
  strip dead token material and record `last_auth_error`.
- Qwen CLI credentials can reconstruct a stored credential from
  `~/.qwen/oauth_creds.json` plus `providers.qwen-oauth` routing state, so main routes work
  without a pool row.
- Anthropic `auth status` recognizes a valid ambient Claude Code login from
  `$CLAUDE_CONFIG_DIR/.credentials.json` / `~/.claude/.credentials.json` and reports logged in
  without mutating `auth.json`. Claude Code adoption remains gated by
  `auth.adopt_external_logins` and the existing macOS keychain path.

### Stored-token request routing

- `oauth::stored_credential` + `pool::Binding::attach_or_stored` make `pool::lease` fall back from
  an empty pool to `providers.<provider>` singleton tokens (Nous, Codex, xAI, MiniMax, Qwen). A
  refresh through that binding writes the provider singleton/shared store back via
  `oauth::refresh_credential_for_root`.
- `custom::oauth_main_route` / `main_route_for_profile` resolve `nous`, `openai-codex`,
  `xai-oauth`, `minimax-oauth` and `qwen-oauth` main routes from config, environment override,
  stored inference/base URL, or provider default (explicit `--base-url` / `model.base_url` win).
  The chat, cron, gateway, RPC and interactive `/model reset` builders use it; `/model --provider`
  accepts stored OAuth logins.
- `hermes model` picks the stored inference URL for those providers when no env override exists.
- `providers::finish` leaves the transport's ambient key alone when an OAuth route has no inline
  key and no pool binding supplied one.
- Auxiliary task calls (`crates/providers/src/auxiliary_client.rs`) resolve stored OAuth
  singletons/pools through `pool::Binding`; an expiring token refreshes before the request and a
  401 refreshes/rotates as before. `pool::Binding::recover` now also recognizes xAI's refreshable
  403 `unauthenticated:bad-credentials` response (`auxiliary_recovery::is_refreshable_auth_error`)
  so stored/pooled `xai-oauth` tokens refresh and retry the same route before a configured
  auxiliary fallback chain runs, with rotated grants written through to `auth.json`. Covered by
  loopback tests in `crates/providers/src/auxiliary_client.rs` (Nous 401 refresh-and-retry; xAI
  403 pool-binding refresh).

## Tests

- `crates/providers/src/oauth/nous.rs` unit tests: shared store shape/permissions, renewal
  identity/order handling, grant-expiry fallback, credential/state round-trip, bounded refresh
  horizon.
- `crates/providers/src/oauth/codex/tests.rs`: CLI import valid/expired/malformed handling,
  principal identity (`chatgpt_user_id` over `sub`), provider-state round-trip and matching-grant
  update.
- `crates/cli/tests/provider_auth_completion.rs` (loopback, no sleeps):
  - Nous deploy/login state, shared store, status grant warning, stored inference URL chat
    routing, refresh write-through, terminal quarantine and logout.
  - Nous shared-store import, fallback when the shared grant is expiring.
  - Codex CLI import, same-workspace self-heal after `invalid_grant`, other-workspace refusal,
    and stored-singleton chat route refresh.
  - Anthropic ambient Claude Code status.
- `crates/cli/tests/provider_auth_catalogs.rs`: existing xAI/MiniMax tests now assert their
  refreshed singleton state was updated.

Commands run (with the workspace shared target dir):

```sh
cargo test -p hermes-providers
cargo test -p hermes-cli --test provider_auth_completion
cargo test -p hermes-cli --test auth_pool --test auth_priority_logout \
  --test codex_oauth --test provider_auth_catalogs --test model_cli --test model_switch
```

## Remaining gaps

- Cross-process auth-store locking and single-use grant fork healing between profiles
  (`agent/credential_pool.py` `_auth_store_lock`, `auth_oauth_grants.py` profile copy stripping /
  forked-grant heal) are not ported; writes still re-read and replace atomically without an
  advisory lock.
- Nous runtime invoke-JWT selection/validation (`agent_key` TTL, clock-skew handling), guest/free
  tier minting and connector handoff, and Portal billing/step-up flows remain unported.
- Automatic Codex CLI adoption during `hermes model` / setup (the interactive offer) is exposed
  only through `auth add openai-codex --from-cli` plus terminal-refresh self-heal; Codex usage
  quota probes/cooldown recovery and the Codex app-server runtime remain open.
- Anthropic Claude Code credential refresh/write-through to its credential file, plugin-provider
  OAuth handlers, Z.ai endpoint probing, and env/singleton pool seeding beyond the OAuth
  singletons above remain open.

## Pool depth: seeding, locking, leases, classifiers and OAuth routes (this slice)

Upstream references: `agent/credential_pool.py` (`load_pool`, `_seed_from_env`,
`_seed_from_singletons`, `_seed_custom_pool`, `_upsert_entry`, `_prune_stale_seeded_entries`,
`acquire_lease`/`release_lease`, `_cool_down_model`, `_mark_failed_entry`),
`agent/credential_pool_errors.py`, `agent/credential_pool_model_cooldowns.py`,
`hermes_cli/auth.py::_auth_store_lock`, `agent/error_classifier.py`,
`agent/anthropic_credentials.py` (`_write_claude_code_credentials`) and `hermes_cli/web_routers/oauth.py`.

### Added

- **Auth-store cross-process lock** (`crates/providers/src/auth_store.rs`): an exclusive sibling
  lock file (`auth.json` -> `auth.lock`, resolving a symlinked store to the real target beside it)
  shared by every read-modify-write transaction in `pool.rs` (`load`, `select`, rotation,
  add/update/move/remove/reset, suppression and logout) and `oauth/store.rs`
  (`save_provider_state`, `clear_provider_state`, `mark_provider_active_if_unset`). Locks are
  reentrant per thread via a depth counter, so nested pool helpers never self-deadlock while
  threads/processes serialize on the kernel lock.
- **Seeding on load** (`crates/providers/src/pool/seeding.rs`, called by `Pool::load` /
  `Pool::load_with_env`):
  - API-key provider environment variables (`provider profile` aliases + credential vars +
    provider-data vars), numbered `VAR_2`, `VAR_3`, ... siblings, `env:VAR` source/label,
    profile-derived base-URL variables, suppression via `suppressed_sources`, and Kimi/Actual/
    LM Studio/Z.AI credential-derived runtime base URLs.
  - OAuth singleton logins from `auth.json` `providers.<id>` for Nous, Codex, xAI and MiniMax
    (Qwen stays available through the existing stored-credential/Qwen CLI fallback), with
    token-derived JWT labels, duplicate-identity protection across
    source spellings, in-place token rotation that clears stale exhaustion and model cooldowns.
  - Anthropic borrowed logins: `.anthropic_oauth.json` (`hermes_pkce`) and Claude Code
    `claude_code` (only when Anthropic is explicitly configured and `auth.adopt_external_logins`
    is not false); their rows are pruned when the explicit source file is gone or an API key is
    the configured auth choice.
- **Soft leases / `max_concurrent`** (`crates/providers/src/pool/lease.rs`, `Pool::acquire_lease`,
  `Pool::acquire_lease_for`, `Pool::release_lease`, `PoolLease` RAII guard): process-wide lease
  counts keyed by auth-store path, default cap 1 (`set_max_concurrent` overrides), least-leased
  selection with priority tie-break, never blocks when every entry is at the cap.
- **Classifier verdicts + per-model cooldowns** (`crates/providers/src/pool/classifier.rs`,
  `pool.rs`, `pool/binding.rs`, `runtime::compaction::ModelFailure`):
  - Error context extraction from JSON bodies, `Retry-After`/`x-ratelimit-reset`/Anthropic unified
    plan-window headers and message grammar, with forced redaction of known secrets and
    credential-shaped text before persistence.
  - Verdicts: billing (402/403 walls, xAI spending-limit code, unverified `out of extra usage`
    short bench), auth, 400 model entitlement (`Codex ChatGPT account` marker / account gates),
    Anthropic/Model 429 rate limits, Nous `usage_window_and_credits_exhausted` 402, OpenCode Go
    429 `upstream_rate_limit` and overload/service verdicts that leave the key healthy.
  - Model-scoped cooldowns (`model_cooldowns`, `model_cooldown_kinds`, entitlement/window kinds)
    on the failed credential and key siblings; selection is model-aware (`select_for`, `peek_for`)
    and `limit_state` excludes entitlement benches.
  - `ModelFailure` now carries a bounded error body and classifier headers; all HTTP model
    adapters attach them, and `ChatModel`'s pooled retry loop feeds them to
    `Binding::recover_error` with the model name for per-model rotation.
- **Anthropic token storage** (`crates/providers/src/oauth/anthropic.rs`, `oauth.rs`): Claude Code
  refreshes write the rotated token triple back to `.credentials.json` (preserving subscription /
  rate-limit metadata and scopes, atomically, failing closed on corrupt files), and seeded
  `hermes_pkce` rows write through to `<profile>/.anthropic_oauth.json`.
- **Dashboard OAuth device flows** (`crates/gateway/src/api_server/dashboard/providers_admin.rs`,
  `oauth/xai.rs`, `oauth/minimax.rs`): one-shot non-blocking poll helpers (`poll_device_token_once`,
  `poll_token_once`, `login_from_token_payload`) power the default driver's xAI and MiniMax
  device-code start/poll routes with singleton + pool persistence; the injectable
  `ProviderOAuthFlow` seam and Nous implementation are preserved.

### Tests (new)

- `crates/providers/src/auth_store.rs`: reentrant lock, cross-thread serialization, symlinked
  store lock target.
- `crates/providers/src/pool/tests.rs`: env/sibling/Kimi seeding, suppression, token
  rotation clearing state, singleton seeding/dedupe, Anthropic Claude Code + PKCE seeding and
  API-key pruning, lease rotation/caps/direct leases, model-scoped cooldown selection and
  `limit_state`, account-wide plan window, entitlement bench, Nous usage-window cap, and
  `Binding::recover_error` body classification + secret redaction + healthy-key verdicts.
- `crates/providers/src/pool/classifier.rs`: billing/unverified/auth/entitlement/usage-window,
  Anthropic model vs account windows, provider-specific 429s, reset parsing, redaction.
- `crates/providers/src/oauth/anthropic/tests.rs`: rotated Claude Code file write preserving
  metadata/scopes and rejecting corrupt files.
- `crates/gateway/src/api_server/dashboard/providers_admin.rs`: loopback default-flow tests for
  xAI (OIDC discovery + device code + pending/approved) and MiniMax (user code + pending/approved),
  asserting state and pool persistence.
- `crates/cli/tests/auth_pool.rs`: profile `.env` key seeds the pool, `auth remove` clears the
  `.env` line and suppresses re-seeding, `auth add` unsuppresses.
- `crates/cli/tests/provider_request_quirks.rs`: Kimi Coding default `max_tokens` applied on the
  Chat Completions wire.

### Remaining gaps (updated)

- Single-use grant fork healing between profiles (`auth_oauth_grants.py` profile copy strip is
  already covered by profile clone; runtime fork heal at `load_pool`, borrowed root read/write
  fallback and root pool row merge are not) and root-shared pool ownership across named profiles.
- Plugin-provider OAuth handlers (`auth_plugin_providers.py`) and plugin credential refresh hooks.
- Nous invoke-JWT selection/TTL validation, guest minting/connector handoff and Portal billing.
- Codex usage quota cooldown probe/early reopen; Z.AI active endpoint probing (the cached detected
  endpoint is honored, but the four-endpoint probe/persist loop is not run).
- Claude Code Keychain mirroring on macOS (file write-through is implemented; Keychain reads remain
  supported for seeding/status) and Anthropic profile-to-root `.anthropic_oauth.json` borrowing.
- Automatic interactive Codex CLI adoption during `hermes model` (still via `auth add --from-cli`
  and terminal-refresh self-heal) and Codex app-server runtime.

## Pool/auth recovery edges (slice 2)

- **Nous invoke-JWT validation** (`crates/providers/src/pool.rs`,
  `crates/providers/src/oauth/nous.rs`, `crates/providers/src/oauth.rs`):
  - `Credential::runtime_key` validates JWT-shaped `agent_key`s (scope
    `inference:invoke`, bounded expiry using issued lifetime when `iat`/arrival are known,
    configurable via stored expiry hints), falls back to a usable `access_token`, and fails
    closed for an expired Nous JWT access token; legacy non-JWT fixture tokens keep their
    previous behavior.
  - `providers.nous` singleton state round-trips `agent_key` and its metadata
    (`agent_key_expires_at`, `agent_key_obtained_at`, `agent_key_expires_in`,
    `agent_key_reused`, `agent_key_id`); `apply_tokens` derives expiry from the invoke
    JWT's issued lifetime and records the agent-key metadata.
- **Pool binding store sync** (`crates/providers/src/pool/binding.rs`): before refreshing
  or recovering a pool-backed credential, the binding adopts a peer process's rotation or
  health change from `auth.json`, drops a row another process removed without renewing or
  writing it back, never refreshes a dead/benched row, and retries with a peer-rotated key
  without a duplicate refresh POST.

### Tests (slice 2)

- `crates/providers/src/pool/tests.rs`: invoke-JWT scope/expiry/fallback cases, Nous state
  agent-key round-trip, and binding peer-rotation/removed-row behavior.
- `crates/providers/src/oauth/tests.rs`: JWT issued-lifetime expiry on token application.

Remaining auth/pool gaps: runtime single-use grant fork heal between profiles and
root-shared pool ownership/borrowed root read-write fallback, Codex quota cooldown
probe/early reopen, Z.AI active endpoint probing, plugin-provider OAuth/refresh hooks,
dashboard PKCE submit, and Claude Code Keychain mirroring.

## Root-shared credential pools and fork healing (slice 3)

- **Named-profile root fallback and write-through** (`crates/providers/src/pool.rs`,
  `crates/providers/src/pool/fork.rs`):
  - A named profile (`<state-root>/profiles/<name>`) with no local rows for a provider reads the
    root `auth.json` slice as a read-only fallback (`Pool::load`, `stored_keys`); sibling profiles
    and the default profile see the same rows.
  - For single-use refresh providers (`anthropic`, `openai-codex`, `xai-oauth`, `nous`) borrowed
    rows are marked borrowed; every pool mutation (selection counts, health/cooldown updates,
    token refresh `update`, resets) writes back to the root rows with an UPDATE-ONLY merge under
    the root auth-store lock, never materializing a profile-local copy or adding/deleting root
    rows. A profile `auth add` takes local ownership of only the newly added row without copying
    borrowed root rows.
  - Plain `Pool::load` into a profile whose `auth.json` is a symlink/hard link to the root store
    skips heal/fallback identity ambiguity via `same_store`.
- **Runtime fork healing** (`heal_forked_single_use_grants`, exported from `pool` and invoked at
  the start of each single-use `Pool::load`):
  - Finds profile pool rows sharing lineage with a root OAuth row (same copied id or shared
    access/refresh token material), keeps the fresher rotation ordered by JWT `iat` then local
    `last_refresh`/`obtained_at` stamps (expiry only orders unstamped pairs), writes it into root
    with status/cooldown fields cleared, and strips the profile copy. API-key rows and independent
    grants with no root counterpart are left intact.
  - Consolidates forked `providers.<id>` device-code blocks (`openai-codex`, `xai-oauth`, `nous`)
    into root when lineage is proven/shared and strips the profile block; consolidates copied
    `.anthropic_oauth.json` singletons into root's singleton (or matching `hermes_pkce` row) and
    removes the profile file; syncs root's singleton and `hermes_pkce` pool row so root's next
    load cannot resurrect a spent generation. Idempotent, best-effort (unreadable stores are left
    untouched), and skipped for aliased root stores.

### Tests (slice 3)

- `crates/providers/src/pool/tests.rs`:
  `borrowing_profile_reads_root_pool_and_writes_through_update_only`,
  `heal_consolidates_fresher_profile_fork_and_strips_the_profile_copy`,
  `heal_keeps_issue_time_order_provider_blocks_and_independent_grants`,
  `heal_strips_profile_pkce_singleton_and_syncs_root_singleton`.

Remaining auth/pool gaps: root `providers.<id>` singleton seeding fallback for a profile with no
root pool rows (root's next load seeds it), root singleton write-through on a borrowed Anthropic
refresh outside heal, Codex quota cooldown probe/early reopen, Z.AI active endpoint probing,
plugin-provider OAuth/refresh hooks, dashboard PKCE submit, and Claude Code Keychain mirroring.

## Root singleton borrowing and Claude Code Keychain mirroring (slice 4)

- **Root `providers.<id>` singleton fallback for named profiles**
  (`crates/providers/src/pool.rs`, `crates/providers/src/pool/seeding.rs`):
  a named profile with no local pool rows and no root pool rows now seeds its
  in-memory entries from the root store's persisted singleton (Nous/Codex/xAI
  `providers.<id>`, root Anthropic `.anthropic_oauth.json`, and borrowed Claude
  Code login) without writing a profile copy. The pool records the singleton as
  borrowed, skips root-row reloads that would drop the in-memory row, and a
  profile `auth add` still owns only its own newly added row.
- **Borrowed root write-through outside heal** (`crates/providers/src/pool.rs`,
  `crates/providers/src/pool/binding.rs`, `crates/providers/src/oauth.rs`):
  `Pool::auth_write_root` resolves the auth-store directory that owns a pool's
  credentials (the root for borrowed single-use rows/singletons, else the
  active profile). `Binding::refresh` passes that directory to
  `oauth::refresh_credential_for_root`, so a rotated borrowed Anthropic
  `hermes_pkce` row writes back to root's `.anthropic_oauth.json` (and borrowed
  provider singletons update root's `providers.<id>`) instead of materializing
  a profile-local singleton; pool-row write-through remains update-only in
  root.
- **Claude Code Keychain mirroring** (`crates/providers/src/oauth/anthropic.rs`):
  - `ClaudeCodeKeychain` trait with `SystemClaudeCodeKeychain` production
    backend (`security find-generic-password -g` read, `security -i`
    `add-generic-password -U` hex write on macOS, no-op lookup elsewhere) and an
    injectable fake seam for tests.
  - `mirror_claude_code_credentials_to_keychain` updates only the Keychain item
    holding the spent refresh token, merges the rotated token triple over
    existing metadata (`subscriptionType`, `rateLimitTier`, account ids,
    scopes) while dropping `refreshTokenExpiresAt`, skips missing or
    different-login items, rejects unreadable items, and fails closed when the
    `security -i` line exceeds the 4095-byte limit.
  - `claude_code_keychain_blocks_refresh` refuses a refresh before the POST
    when the matching Keychain item is too large to update safely; file
    write-through still happens before mirroring, and
    `write_claude_code_credentials_with_keychain` provides the deterministic
    file+mirror seam.

### Tests (slice 4)

- `crates/providers/src/pool/tests.rs`:
  `named_profile_falls_back_to_root_provider_singleton_and_refreshes_into_root`,
  `borrowed_root_anthropic_singleton_refresh_writes_through_at_root`
- `crates/providers/src/oauth/anthropic/tests.rs`:
  `keychain_mirror_preserves_metadata_updates_scopes_and_skips_other_logins`,
  `keychain_line_limit_and_unreadable_item_fail_closed`,
  `write_claude_code_credentials_with_keychain_writes_file_then_mirrors`

Remaining auth/pool gaps (slice 4): Codex usage quota cooldown probe/early
reopen, Z.AI active endpoint probing (the cached detected endpoint is honored,
but the four-endpoint probe/persist loop is not run), plugin-provider
OAuth/refresh hooks, dashboard PKCE submit, automatic interactive Codex CLI
adoption, and Codex app-server runtime. Claude Code Keychain mirroring is
bounded to the `security` CLI seam (the production backend is macOS-only).
