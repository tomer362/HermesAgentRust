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
