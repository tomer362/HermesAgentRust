# Secrets and Vault Flows — Parity Notes

See also `docs/parity/SECURITY_REDACTION_PARITY.md` for the redaction depth slice
(control-split tokens, mode distinctions, secret-reader references, file-read refusal
policies and terminal/egress helpers).

Upstream reference: `NousResearch/hermes-agent@403e21026342e4fb5856fee10926213e10b9e678`
(read-only checkout at `/Users/rachelbernadsky/tmp/hermes-agent-upstream`).

## Upstream sources inspected

- `agent/vault_store.py`, `agent/vault_backends/{local,base,plugin,browser,onepassword,bitwarden}.py`,
  `agent/vault_backend_registry.py`, `agent/vault_keychain.py`
- `agent/secret_sources/{base,registry,cache,command,bitwarden,onepassword}.py`
- `hermes_cli/subcommands/{secrets,vault,security}.py`, `hermes_cli/vault.py`,
  `hermes_cli/secrets_cli.py`, `hermes_cli/_secrets_common.py`, `hermes_cli/onepassword_secrets_cli.py`
- `hermes_cli/config.py` (`_expand_env_vars`, `_is_non_env_secret_ref`, config get/set credential
  handling), `hermes_cli/config_secret_refs.py`, `hermes_cli/config_secret_display.py`
- `agent/redact.py`, `agent/redact_secret_sources.py`, `agent/redact_vault_values.py`,
  `agent/secret_scope.py`
- Upstream tests: `tests/agent/test_vault_store.py`, `test_vault_key_storage.py`,
  `test_vault_keychain_native.py`, `test_redact_secret_sources*.py`,
  `tests/hermes_cli/test_config_secret_refs.py`, `test_vault_key_cli.py`,
  `tests/secret_sources/test_applied_secret_redaction.py`, and the Bitwarden/1Password suites.

## Implemented slice

### Local encrypted profile vault (`crates/config/src/vault/{mod,items,keychain,backends,preview}.rs`)

- Profile-scoped store at `<profile>/vault/`:
  - `vault.key` — 32-byte random key created `0600`; existing keys are never replaced while
    ciphertext exists and loose permissions are repaired to `0600` on read.
  - `vault.json.enc` — authenticated encrypted JSON envelope (`0600`, atomic temp-file replace,
    directory fsync); the `vault/` directory is `0700`.
  - `.vault.lock` — advisory file lock held across every read-modify-write and first key creation
    (upstream `_locked`), so concurrent processes cannot drop items or mint competing keys.
  - `vault.lock` — persistent non-interactive lock marker (`0600`); reads, writes, listings and
    reference resolution fail closed with `vault is locked` until `vault unlock` verifies the key
    decrypts the vault and removes the marker.
  - Opt-in OS keychain mode (`vault.key_storage: keychain`): `vault.keyref` (JSON pointer, `0600`,
    atomic, `vault_dir` ownership marker) names a per-profile entry (`vault-<random hex>`) in an
    injectable `KeychainBackend`. The default `CommandKeychain` runs macOS `security` or Linux
    `secret-tool` (secret on stdin on Linux) through the `CommandRunner` seam; unsupported platforms
    or an unreachable keychain fall back to the `0600` `vault.key`. `migrate_key` writes and
    verifies the destination decrypts the vault before removing the source, keeps the file when
    the keychain cannot return the key, fails closed on a conflicting key, and never deletes a
    copied pointer's shared entry. `vault key [migrate --to keychain|file]` reports location/mode and
    persists `vault.key_storage`; doctor/config-check repair loose `vault.key`/`vault.keyref` modes.
  - The same encrypted payload stores upstream-compatible autofill items (`login`, `payment`,
    `address`) alongside generic named secrets, preserving older payloads via `serde(default)`.
    `add_item` validates labels/kinds, normalizes exact origins (`normalize_origin`: lowercase host,
    default ports stripped, browser-style IPv6), validates login identifier metadata
    (`email`/`phone`/`username`), requires payment/address fields, and normalizes authenticator
    seeds (`otpauth://totp/...` or base32; optional `|digits|period|algo` for non-defaults).
    Metadata listing (`list_items`) never decrypts values; `resolve_secret` is explicit server-side
    use and registers every resolved value for exact-value redaction; `remove_item` is by handle.
    RFC 6238 TOTP minting (`totp_now`, injectable timestamp) uses `ring::hmac`.
- ChaCha20-Poly1305 AEAD via `ring` (already in `Cargo.lock` through rustls), random key/nonce via
  `ring::rand::SystemRandom`, `hex` encoding. No new heavy crypto dependency and no `unsafe`.
- CRUD API (`init`, `status`, `list`, `get`, `require`, `set`, `rotate`, `remove`, `lock`,
  `unlock`, `harden_permissions`), metadata-only listing, timestamps, strict secret-name
  validation, safe error type that never includes values, keys or ciphertext.
- Tampered ciphertext, wrong key, missing key with existing ciphertext and bad key file all fail
  closed; `set`/`init` never mint a replacement key over existing ciphertext.

### Secret reference syntax and resolution (`crates/config/src/secret_refs.rs`)

- Existing syntax preserved:
  - `${VAR}` and `${env:VAR}` resolve through profile `.env` layers + process env; unresolved
    placeholders stay verbatim (existing tests preserved).
  - Non-env external prefixes (`${bitwarden:...}`, `${file:...}`, etc.) remain verbatim, matching
    upstream's config expansion behavior.
- Added local profile-vault syntax: `${vault:NAME}` and alias `${secret:NAME}` (validated names,
  embedded in larger strings too).
- Vault references resolve fail-closed on locked vault, missing key, decryption/corruption error,
  invalid reference/name or absent secret. Error messages carry only source/name/status, never
  values or key material. Resolved values register in the exact-value redaction registry.
- `document::merged_config_for_profile(root, raw)` expands env refs, applies the managed overlay,
  then resolves vault refs. Editing paths keep using `merged_config` so `${...}` templates are
  never baked into `config.yaml`.
- Model/provider fields: `ModelConfig::parse_for_profile` resolves fields on `model`,
  `custom_providers`/`providers`, native Bedrock/Gemini/Azure credential fields, headers and
  `auxiliary.compression`; wired into CLI chat/runtime, model/fallback commands, gateway, RPC,
  delegation and background review. `DelegationConfig::parse_for_profile` resolves route fields.
- MCP fields: `tools::mcp::config::parse_servers_with_profile` / `try_load_servers` resolve
  `${vault:...}` / `${secret:...}` in every server string (`command`, `args`, `env`, `headers`,
  `url`, OAuth, TLS, proxy, lifecycle) before env/context interpolation; failures omit/error the
  MCP config and never print the secret. `hermes mcp test` uses the checked path.
- `hermes config get/show` and `hermes dump` resolve secret refs fail-closed; `hermes config set`
  still stores literal credentials in `.env` and keeps `${...}` references untouched; `config
  check`, `doctor`, and `dump` diagnose vault state without values; `migrate xai` operates on raw
  `config.yaml` and never writes expanded values.

### CLI (`crates/cli/src/{secrets_cmd,vault_cmd}.rs`)

- `hermes secrets list|set|remove|rotate|resolve [--json]`:
  - non-interactive value input via positional/`--value`, `--stdin`, `--value-env`, or
    `--generate` (32-byte secure random hex); outputs never echo values.
  - `rotate` requires an existing name; `resolve` handles `${VAR}`, `${env:VAR}`,
    `${vault:NAME}`, `${secret:NAME}` and fails on unresolved/missing/locked/decrypt errors.
- `hermes secrets bitwarden status|setup|token|sync|disable|install` and
  `hermes secrets onepassword status|setup|token|set|remove|sync|disable` (aliases `op`,
  `1password`):
  - bounded non-interactive replacements for the upstream setup/token/disable/config-mapping
    wizard flows. `setup`/`token` verify against the manager CLI (`bws project list`, `op whoami`)
    through the injectable runner seam unless `--no-verify`, store the token in the profile `.env`
    only after verification succeeds, write comment-preserving config edits (`secrets.<source>.*`),
    and never print the token. `set`/`remove` validate `op://` references and edit
    `secrets.onepassword.env.<VAR>`; malformed scalar config sections are coerced safely.
    `sync` delegates to the shared source preview/apply path (names/statuses only); `disable`
    writes `enabled: false`; `install` verifies/reports an existing `bws` path (no network
    downloads). `bitwarden.binary_path` is now honored by the fetch path, and token rotation clears
    stale `bws_cache.json`/`op_cache.json`.
- `hermes vault init|status|list|set|get|remove|add|rm|sources|key|lock|unlock [--json]`:
  - idempotent `init`, metadata-only `status`/`list` (generic secrets + autofill metadata with no
    values), explicit `get` output, fail-closed `lock`/`unlock`. Key permissions (`0600`) and
    keychain/keyref state are reported and repaired.
  - `add` creates login/payment/address items non-interactively: login passwords come from
    `--password-stdin`, `--password-env` or `--generate-password` (never argv), optional TOTP seed
    from `--otp-secret-env`, payment/address fields via repeatable `--field KEY=VALUE`; output
    contains only metadata/handle. `rm <handle>` removes by id.
  - `sources [--enable NAME|--disable NAME] [--json]` reports local/1Password/Bitwarden status and
    writes `vault.<name>.enabled` (disabling locks the in-memory manager session; hand-edited
    scalar `vault: true` is coerced to a mapping).
  - `key [--json]` prints file/keychain location, configured storage and keychain backend;
    `key migrate --to keychain|file` migrates verified and persists `vault.key_storage`.
- `hermes security audit` was inspected; no new behavior changed there. It remains the OSV
  supply-chain audit slice.

### RPC and dashboard vault routes (`crates/rpc/src/vault.rs`, `crates/gateway/src/api_server/dashboard/vault.rs`)

- JSON-RPC methods mirror upstream `tui_gateway/methods_vault.py`: `vault.list`,
  `vault.add`, `vault.remove`, `vault.sources`, `vault.source.set`, `vault.unlock`,
  `vault.lock`, `vault.preview.fill`. Error code `5095` covers vault validation/store failures;
  `vault.add` scrubs submitted secret values from error text; `vault.unlock` scrubs the master
  password. All methods run on the blocking pool and honor `profile` param validation.
- Dashboard routes under the existing auth/CSRF gate: `GET /api/vault` (status, metadata-only
  items, source rows), `POST /api/vault/items`, `DELETE /api/vault/items/{id}`,
  `POST /api/vault/lock`, `POST /api/vault/unlock`, `POST /api/vault/local/lock`,
  `POST /api/vault/local/unlock`, `GET/PUT /api/vault/sources`, `POST /api/vault/preview/fill`.
  Audit rows record metadata/result only (never secrets, passwords or item payloads).
- External login managers (`VaultRuntime` in `vault/backends.rs`): local + 1Password (`op`) +
  Bitwarden Password Manager (`bw`) detection from configured `binary_path`/PATH, opt-out
  `vault.<name>.enabled`, metadata listing (login titles, origins, allowed origins, username
  identifiers), handle lookup/resolution, TOTP resolution, and per-profile in-memory session
  tokens with idle TTL and lock-generation fencing. Unlock uses `op signin --raw` with the master
  password on stdin or `bw unlock --raw --passwordenv HERMES_BW_MASTER` with the password in the
  child-only environment (never argv, disk or logs); all CLI calls go through `CommandRunner`.
- Preview fill (`vault/preview.rs`): injectable `PreviewPageBackend` pins the page origin, checks
  the saved item's exact origin BEFORE resolving the password, runs the guarded fill script and
  returns only `{success, filled_fields, origin, error_type}`. Backend/eval failures discard
  backend text and report fixed safe text; the default `UnavailablePreviewBackend` fails closed
  with `preview_unavailable`. Resolved values register in the redaction registry.
- Browser tool `browser_vault` (`crates/tools/src/browser/vault.rs`) now uses the encrypted
  profile `VaultStore` (no plaintext `items.json`), lists metadata only, checks origin before
  resolving secrets, supports `fill` and stored-seed `enter_code` (TOTP typed into the page,
  never returned), and keeps its bounded compatibility wrapper for tests. It attaches one CDP
  page session before reading the origin and pins every later script/keystroke to it. Login
  fills inspect/stamp controls with the ported classifier (`crates/config/src/vault/login_controls.rs`),
  select the best password/identifier control (with form-scoped fallback and OTP/new-password
  exclusions), write the password via the stamped guarded JS script, type the identifier through
  trusted CDP `Input.insertText` only when the frame probe is clear (focus is asserted before
  each insert, origin is re-checked in-page, bulk failures clear and retry key-by-key, and the
  read-back must report `landed` for every field), remove all inspection stamps on every exit,
  and report only counts/metadata. `enter_code` classifies OTP controls (including unmistakable
  single-digit split boxes), fills through the same stamped guard, reads back, and unstamps.
  Pure classifier/script builders cover login, OTP, and checkout payment/address selections
  (upstream `vault_login_classifier.py`).

### Diagnostics and redaction

- `hermes doctor` adds `◆ Secrets & Vault`: vault readability/lock/corruption/key mode, unresolved
  vault reference failures with issue entries (`--fix` repairs loose key modes).
- `hermes config check` reports locked/corrupt vault, loose key permissions and unresolved vault
  references as saved-configuration diagnostics; `config show` shows vault state.
- `hermes dump` resolves config refs fail-closed and applies exact-value redaction before output.
- Exact-value redaction registry (`hermes_config::vault`) is invoked at the start of
  `hermes_tools::redact::redact_impl`, so text/file/code-output/delegate/session redaction paths
  scrub opaque vault secrets that shape patterns cannot recognize before shape passes can partially
  transform them. Vault and secret-source forms are bounded per profile scope (and per publisher
  origin); text redaction uses the active profile scope when one is activated and falls back to the
  legacy union when library users have no active profile. Secret-source publishes replace that
  origin's exact set (including empty maps for revocation/disabled sources) and register JSON/URL
  escaped forms, CR/LF-stripped joins, and PEM body lines from raw or JSON-embedded key values.

### External secret sources (`crates/config/src/secret_sources/`)

- Contract and orchestrator in `secret_sources/mod.rs` mirror upstream
  `agent/secret_sources/{base,registry}.py`: `SecretSource` trait with name/label/shape/scheme,
  bootstrap-token and launch-only protections (`HERMES_MANAGED_DIR`, `HERMES_HOME`, …),
  `ErrorKind` taxonomy, `FetchResult`, registration validation (name/API version/duplicate/scheme
  collision), and ordered registry. `apply_all` enforces mapped-over-bulk precedence, first claim
  wins with conflict warnings, `override_existing` (never across sources), `preserve_existing`,
  named-profile credential aliasing, malformed-config tolerance, and a wall-clock fetch timeout.
- Backends:
  - `command.rs` — POSIX helper via `/bin/sh -c`, requested key only in `HERMES_SECRET_KEY`,
    piped/captured stderr, 1 MiB output cap, hard timeout (default 3s), KEY=VALUE parsing with
    one-layer quote stripping, structured failure text without command/stderr/values.
  - `bitwarden.rs` — `bws secret list --output json -- <project>` with minimal allowlisted child
    env (`BWS_ACCESS_TOKEN`, `BWS_SERVER_URL`/`BWS_CONFIG_FILE`/`BWS_PROFILE`), strict project
    UUID and server URL validation (HTTPS, loopback-only HTTP, no embedded credentials), error
    classification (HTTP status + text rules), bounded 429 retries with injectable sleeper,
    plaintext disk cache `bws_cache.json` (0600/0700, TTL, key fingerprint of token/project/server,
    stale fallback only for network/timeout/rate-limit, never auth failures).
  - `onepassword.rs` — validated `op://` bindings from `secrets.onepassword.env`, `op read -- <ref>`
    with minimal allowlisted env (`OP_SERVICE_ACCOUNT_TOKEN`, `OP_SESSION_*`, Connect/account
    names), empty-value fail-closed per reference, warnings without values, complete-only cache
    `op_cache.json`, auth-fingerprinted keys.
- `cache.rs` implements the shared L1/L2 cache substrate (0600 atomic writes, TTL zero disables
  both layers, legacy `<profile>/cache/<name>` copy deleted without being read).
- Injectable seams: `CommandRunner` (default `SystemCommandRunner`, plus fake runners in tests),
  binary resolvers (`bws`/`op` PATH or pinned paths), sleeper, and per-fetch `FetchContext` with
  explicit clock (`now_unix`) and profile-scoped environment view; process env is never mutated.
- Profile integration: `hydrate_profile_secret_sources` / `hydrate_with_registry` publish applied
  values into a bounded per-profile in-memory overlay consulted by `ProfileEnv::resolve` and
  `Credential` lookups, so `${VAR}` resolves in `config get/show/check`, `dump`, doctor, MCP config
  loading, and `secrets resolve`. Applied values are registered for exact-value redaction with
  upstream-like classification (`vault::register_secret_source_values_for`: secret-named or
  credential-shaped values, multiline/PEM body lines, bounded per-scope forms; mundane bulk config
  such as `AWS_REGION=eu-central-1` is never scrubbed).
- Per-profile hydration bookkeeping/reconciliation (`secret_sources/lifecycle.rs`): each
  profile tracks which source supplied which applied names (value-free snapshots, `Debug` never
  prints values, bounded to 256 tracked profiles). Full reconciliation reports an
  added/changed/revoked `HydrationDelta` and revokes values a disabled, removed or failing
  source no longer supplies from the overlay and the `secret-sources` redaction origin;
  single-source `sync --apply` preserves the other sources' last snapshot and lets the synced
  source win names it now supplies; `revoke_profile_secret_sources` drops overlay, redaction and
  bookkeeping together. The gateway api_server applies the served profile's enabled sources at
  startup before reading `API_SERVER_KEY` (upstream startup env injection), while CLI/config/
  doctor/MCP/secret-scope paths keep hydrating through the same bookkeeping.
- CLI selectors (`crates/cli/src/secrets_cmd.rs`): `hermes secrets sources [--json]` lists
  registered sources with static health diagnostics and applied names only; `hermes secrets sync
  [--source NAME] [--apply] [--json]` previews/applies enabled sources (names/statuses only, never
  values); `hermes secrets resolve` hydrates profile sources for `${VAR}` and resolves direct
  `${bws:KEY}` / `${op:ENV}` / `${command:KEY}` references fail-closed.
- Pinned `bws` acquisition (`crates/config/src/secret_sources/bws_install.rs`): upstream
  `pm/security_packages.py` + `pm/lock.json` pin `bws-v2.0.0` per target (darwin universal,
  linux x64/arm64 musl, Windows x64/arm64) with URL + SHA-256; `BwsDownloader`,
  `BwsArchiveExtractor` and `CommandRunner` seams are injectable. The built-in downloader runs a
  bounded HTTPS `curl` fetch through the shared runner (no new HTTP dependency); the ZIP reader
  accepts stored/deflated entries only, caps decompressed size, verifies CRC, and rejects
  encrypted/zip64, symlink and path-traversal entries. Install verifies the archive digest before
  extraction, atomically writes `<profile>/tools/bws/<version>/<target>/<bws|bws.exe>` (`0755`)
  and probes `--version`; binary lookup is explicit path → PATH → managed copy.
  `BitwardenSource::fetch` honors `auto_install` (default true) by installing the pinned copy on a
  miss and fails safely with `BinaryMissing` when installation is disabled or fails.
  `hermes secrets bitwarden install [--force]` reports an existing binary without `force` and
  installs/repairs through the CLI downloader seam (`HERMES_PLUGIN_DOWNLOAD_MAP`/archive dir/local
  path/bounded HTTPS); wrong checksums leave the profile tool store untouched.
- Interactive prompt/wizard seam (`crates/cli/src/secret_prompt.rs`): port of upstream
  `hermes_cli/secret_prompt.py` and the `_secrets_common.py` prompt helpers. The masked char
  collector (backspace, Enter, Ctrl-C interrupt, EOF, ESC ignored, mask feedback) and POSIX key
  reader (CSI/SS3/console function-key sequences folded to one ESC; lone ESC keeps following
  text) are pure/injectable; `SecretPrompt`/`TerminalPrompt` provide the interactive surface
  (`rustix::termios` raw mode on Unix, line fallback elsewhere). `secrets_cmd::run_with_seams`
  threads prompt/runner/installer seams through the CLI. On a TTY, `secrets bitwarden setup`
  prompts for a masked token, Bitwarden region (US/EU/self-hosted menu, Enter keeps existing),
  project picker from `bws project list`, auto-installs `bws` when absent, and test-fetches before
  persisting so a failed fetch never replaces the working `.env` token; `secrets bitwarden token`
  and `secrets onepassword token` prompt masked when the flag is omitted. Non-TTY invocations keep
  the fail-closed flag-required errors (`No TTY — pass the token with --…` / missing setup flags).
- Startup status/provenance formatting (`secret_sources/mod.rs`): `applied_source_for(root, var)`,
  `format_secret_source_suffix` (`" (from Bitwarden)"` / registry label / raw source name; empty
  for `.env`/shell) and value-free `format_startup_report` lines (per-source applied counts,
  errors, remediation hints, warnings, conflicts). Gateway boot logs the status lines to each
  profile's `gateway.log` (redacted sink).
- Multiplex profile-tree reconciliation (`secret_sources/mod.rs`, `lifecycle.rs`): every hydrated
  profile now records source ownership (including the single-source sync priority source) for
  metadata-only provenance. `reconcile_profile_tree_secret_sources` + `reconcile_profile_tree_builtin`
  hydrate the served profile, the default root (when it is a sibling) and every named sibling
  profile under `profiles/` with isolated per-profile overlays/redaction scopes, and revoke any
  tracked profile removed from that tree (overlay, redaction origin and bookkeeping together,
  returning value-free revoked names/profiles). Gateway startup (`GatewayState::from_environment`)
  uses the tree reconciliation before reading `API_SERVER_KEY` and logs value-free revocation
  counts. CLI/doctor/MCP paths share the same bookkeeping.
- Doctor (`◆ Secrets & Vault`) applies enabled sources once and reports per-source applied/skipped
  counts, failures with `ErrorKind`, remediation hints, conflict warnings, and malformed `secrets:`
  sections without printing values.

## Tests added

- `crates/config/src/secret_sources/lifecycle.rs` and `secret_sources/mod.rs`:
  full-reconciliation added/changed/revoked deltas and revocation of overlay/redaction forms,
  single-source sync preserving other sources, value-free snapshots/Debug, revocation cleanup;
  registry validation, precedence/conflicts, protection and
  preserve guards, profile alias, timeout isolation, cache TTL/0600/legacy-path behavior, command
  runner seam + failure redaction + gated real shell helper, Bitwarden URL/UUID validation, JSON
  parsing, auth-failure classification, rate-limit retry with injected sleeper, stale-vs-auth cache
  semantics, 1Password reference validation/runner seam/complete-only cache, profile hydration
  overlay/config resolution/redaction classification.
- `crates/cli/tests/secret_sources_cli.rs`: command-source selectors/sync/resolve/doctor/no-leak
  behavior, failing Bitwarden source diagnostics and fail-closed `${bws:...}` resolution.
- `crates/config/src/secret_sources/bws_install.rs`: pinned artifact matrix/target mapping,
  stored/deflated ZIP extraction, limit/CRC/traversal/symlink/garbage rejection, checksum gate,
  atomic executable install, warm-install probe, runner seam and download-map refusal of plain
  HTTP; `bitwarden.rs` tests cover injected auto-install failure, disabled `auto_install` and
  managed binary discovery; CLI `secrets_vault_cli.rs` covers deterministic install download
  checksum rejection and non-TTY secret setup/token fail-closed behavior.
- `crates/cli/src/secret_prompt.rs` and `crates/cli/src/secrets_cmd.rs`: masked collector
  backspace/Enter/interrupt/EOF/ESC/mask feedback, POSIX CSI/SS3/console key folding, `select_index`
  validation/blank/EOF, component-scoped interactive Bitwarden wizard with fake prompt/runner
  (region/project selection, test fetch, failed fetch preserving the old token, masked token
  prompts for both managers, non-TTY errors).
- `crates/config/src/secret_sources/mod.rs` and `lifecycle.rs`: value-free startup report lines
  (counts/hints/warnings/conflicts), `format_secret_source_suffix`, per-profile tree
  reconciliation with sibling isolation, disabled-source revocation and removed-profile
  revocation (overlay + redaction scope).
- Existing `crates/config/src/vault/mod.rs`, `secret_refs.rs`, `crates/tools/src/mcp/tests.rs`,
  `crates/tools/src/redact/text.rs`, and `crates/cli/tests/secrets_vault_cli.rs` vault tests remain
  green.

- `crates/config/src/vault/mod.rs`: temp-dir init/modes/0600, CRUD metadata, lock/unlock, tampered
  ciphertext/missing-key fail-closed, deterministic injected-nonce AEAD roundtrip/tamper, redaction
  registry bounds, encrypted autofill add/list/resolve/remove validation, keychain mode/migration
  with an in-memory backend, keychain-unavailable file fallback.
- `crates/config/src/vault/items.rs`: origin normalization/IPv6/default ports, OTP seed
  normalization/`otpauth://totp`, deterministic RFC 6238 TOTP vectors, item validation/error
  scrubbing.
- `crates/config/src/vault/backends.rs`: injected `CommandRunner` Bitwarden/1Password unlock/list/
  resolve/lock flows (password only in child env/stdin, never argv), TOTP/handle validation,
  source toggles + scalar-section coercion.
- `crates/config/src/vault/mod.rs`, `profile_create.rs`: keychain clone entry adoption
  (`own_copied_key`), discard-on-failed-publication guard, moved/renamed vault lazy adoption
  without deleting the shared source entry, and clone failure when the keychain is unreachable.
- `crates/config/src/secret_sources/bitwarden.rs`: encrypted cache write/read/fallback semantics
  (plaintext removal, mode 0600, tamper/wrong-key/expired rejection, transport-only stale
  fallback, token rotation cache clearing).
- `crates/config/src/vault/preview.rs`: injected `PreviewPageBackend` origin guard before
  evaluation/secret resolution, metadata-only result, fixed unavailable errors.
- `crates/tools/src/browser/mod.rs` and `vault.rs`: payment/address fills with origin guard,
  confirmation decline/accept and sealed-field redaction; address fill requires no card prompt;
  external-manager unlock prompt success/unavailable, auto-unlock on fill, and master password
  child-env-only transport.
- `crates/gateway/src/api_server/dashboard/vault_tests.rs`: loopback dashboard route lifecycle
  (auth gate, add/list/remove, sources toggle, local lock/unlock, external unlock with fake runner,
  preview fill, audit rows with no secrets).
- `crates/rpc/tests/vault_rpc.rs`: JSON-RPC method contract tests (code 5095 validation,
  metadata-only listing, remove idempotency, preview origin guard/injected backend, external
  runner unlock/list/lock/source toggle, scalar config coercion, no secret leakage).
- `crates/cli/tests/secrets_vault_cli.rs`: adds autofill CLI lifecycle/permissions/key/sources
  flows and fake-binary `secrets bitwarden|onepassword` setup/status/token/sync/disable/set/remove
  flows.
- `crates/config/src/secret_refs.rs`: source classification, vault/env resolution, fail-closed
  locked/missing errors, recursive config values, model/custom-provider/config resolution.
- `crates/tools/src/mcp/tests.rs`: vault refs in MCP args/env and fail-closed locked/missing.
- `crates/tools/src/redact/text.rs`: exact-value vault redaction.
- `crates/tools/tests/redaction_security.rs`: mode distinctions, control-split, Telegram/phone/
  Webapp/Azure/secret-reader passes, registry-scope and file-read refusal tests.
- `crates/cli/tests/secrets_vault_cli.rs`: non-interactive vault/secrets lifecycle and 0600/0700
  permissions, lock/unlock enforcement across CLI/config, tampered vault no-leak, config/doctor/
  dump redaction & fail-closed behavior, key permission diagnostics/fix, migrate-xai reference
  preservation, autofill add/list/rm/lock/sources/key flows, and fake-binary external secret
  source CLI flows.
- `crates/tools/src/browser/vault.rs` tests updated for encrypted storage: metadata-only listing
  and encrypted envelope never containing the password; the browser CDP loopback tests exercise
  the classifier/stamped fill/read-back/trusted-typing flow.
- `crates/config/src/vault/login_controls.rs`: classifier scoring/exclusions, NFKD folding,
  password/OTP/checkout selection, split-OTP-box rules, stamped script origin guards/no-secret
  metadata, and tolerant inspected-control parsing. All scripts are tested with deterministic
  generated-source assertions (no browser/node dependency).

All tests use deterministic temp directories; crypto tests use an injected fixed nonce for the
roundtrip check and real `ring` randomness for storage operations. No network is required.

## Deliberate gaps / differences from upstream

- **Crypto and wire format**: upstream uses Python Fernet (AES-128-CBC + HMAC) with a Fernet key;
  this port uses ChaCha20-Poly1305 with a 32-byte key and a JSON envelope. Existing upstream
  `vault.json.enc` files are not readable and there is no migration; the key file format also
  differs.
- **Vault item model**: login/payment/address items, origin normalization, identifier metadata,
  allowed origins, TOTP seeds + `enter_code`, the login-control classifier, multi-step stamped
  fill verification, and trusted CDP identifier typing are ported. The browser tool now fills
  saved cards and addresses through the guarded stamped JS path after the exact-origin guard;
  card fills require an explicit human confirmation and external-manager unlock/fill use an
  injectable `VaultPromptSurface` (`UnavailableVaultPrompts` fails closed headlessly; prompts
  never guess a master password, and `browser_vault action=unlock` shares the surface). Payment
  writers register every card value for exact-value redaction. Remaining gaps: the prompt
  surface is a trait seam rather than wired interactive TUI/Desktop/dashboard approval cards,
  and `save_login` / plugin login backends remain prompt-unavailable/not ported.
- **Key storage**: opt-in `vault.key_storage: keychain` with `vault.keyref` and
  `vault key migrate --to keychain|file` is ported behind the injectable `KeychainBackend` seam.
  Default command backend uses macOS `security` (which accepts `-w <key>` in argv as its CLI
  contract) or Linux `secret-tool` (key on stdin); Windows and headless/unavailable keychains fall
  back to the `0600` file. Profile clones give a copied keychain vault its own entry before
  publication (`own_copied_key`, returning a handle discarded on failure), and a moved/renamed
  vault lazily adopts a new entry on first read without ever deleting the shared source entry.
  `profile_transfer` still excludes the vault directory from export/import. Not ported: Python
  `keyring` package/extra plumbing and keychain UI prompts.
- **Lock semantics**: `vault lock` is a persistent marker file and `vault unlock` verifies the
  key; there is no process-session unlock token or interactive master-password prompt. A user with
  file access to `vault.key` can remove the marker; this matches upstream's "0600 files OK" local
  model but is not an OS-isolated secret service.
- **External secret sources (remaining gaps)**: Bitwarden/1Password/command backends, apply
  orchestrator, profile overlay/redaction integration, CLI selectors, doctor diagnostics,
  interactive TTY wizard/prompts, pinned `bws` install/auto-install, startup status/provenance
  formatting and bounded non-interactive `hermes secrets bitwarden|onepassword` flows are ported
  above. `secrets.bitwarden.encrypted_cache` is honored: with
  `enabled: true` fresh entries and the last-good outage cache are written to
  `bws_cache.enc.json` (HKDF-SHA256 key from the access token, ChaCha20-Poly1305 authenticated
  envelope with the serialized cache key as AAD; legacy plaintext `bws_cache.json` and `cache/`
  copies are removed unread), stale fallback is bounded by `max_stale_seconds` and only applies
  to network/timeout/rate-limit failures, and token rotation clears both plaintext and encrypted
  cache files. Per-profile hydration/reconciliation/revocation bookkeeping and gateway startup
  tree reconciliation (served profile, default root and sibling profiles, with removal revocation)
  are ported (above). Interactive prompts use the injectable `SecretPrompt` surface; the default
  `TerminalPrompt` does raw masked input on Unix ttys and a visible line fallback on non-Unix
  platforms (no Windows `msvcrt` raw-mode reader), and wizard/prompt tests inject the seam rather
  than a PTY. `bws` acquisition installs only the pinned `bws-v2.0.0` archive into
  `<profile>/tools/bws/<version>/<target>/` (not upstream's full multi-package PM store; no
  Windows `vcruntime140.dll` staging), uses `curl`/the CLI download map for downloads (no HTTP
  library in `hermes-config`), and has no periodic background refresh of sibling profiles after
  gateway startup. Not ported: plugin-provided secret source hydration/fetch bridge (worker-side
  `register_secret_source` descriptors exist, but they are not registered into the external
  source registry or hydrated), and the Python PM extra/checksum-signature pipeline beyond the
  pinned `bws` archive. The upstream backends are subprocess-driven (`bws`/`op`/`/bin/sh`); the
  injectable executable runner seam is used for deterministic tests, with no direct HTTP
  secret-manager client. `${bws:...}`/`${op:...}` placeholders in `config.yaml` remain verbatim
  during config expansion (matching upstream startup env injection); direct external references
  resolve through `hermes secrets resolve`.
- **Config reference scope**: upstream intentionally does not resolve `${vault:...}` inline in
  `config.yaml` (external sources inject env vars); this port adds inline `${vault:NAME}` /
  `${secret:NAME}` resolution as requested, while keeping env/external behavior compatible.
- **Redaction registry**: exact-value registry is profile-scoped (active scope used for text
  redaction; legacy union remains for callers with no activated profile), bounded to 64 forms per
  scope/origin, and never persisted. Vault values register as they resolve rather than on every
  config load; secret-source hydration publishes/replaces the `secret-sources` origin so values a
  source stops supplying are unmasked. Log listeners do not yet carry a per-record profile scope in
  this port, so they scrub the process active profile.
- **Diagnostics**: `config check` reports secret/vault problems as diagnostics without changing
  its exit status (matching config-check warning behavior); `doctor` fails with issues and
  repairs loose `vault.key`/`vault.keyref` modes. Dashboard vault routes are HTTP JSON/loopback
  endpoints; no interactive prompts, TUI/dashboard vault *unlock prompt cards* (the Settings
  panel passes the master password directly to `vault.unlock` / `POST /api/vault/unlock`), or
  gateway multiplex per-profile secret scope isolation beyond the active-profile resolver are
  ported. Manager session tokens are per process runtime instance (the dashboard state and embedded
  `RpcServer` do not share manager unlock state across separate server instances); the browser
  tool lists locked enabled managers under `locked` and resolves external-manager handles once
  unlocked (prompting through the injected `VaultPromptSurface`).
- **`security` subcommand**: upstream `hermes security` is the OSV supply-chain audit; no vault
  command is attached there. The existing Rust `security audit` behavior is unchanged.
