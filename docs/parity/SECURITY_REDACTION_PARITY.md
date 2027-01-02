# Security redaction, secret-reader and file-read shallow-depth slice

Bounded extension on branch `feat-security-redaction-depth` from `dev/port` (`acc0206`),
compared with upstream `403e21026342e4fb5856fee10926213e10b9e678`:
`agent/redact.py`, `agent/redact_{control_split,connstr,credential_stores,db_url,headers,
partial_keys,secret_sources,spaced_cfg,vault_values,command_segments}.py`,
`agent/redaction/field_dumps.py`, `agent/file_safety.py`,
`tools/file_tools*.py`, `hermes_cli/{hooks,approvals_test}.py`, `hermes_cli/subcommands/
{hooks,approvals,security}.py`, `hermes_cli/security_audit_startup.py`,
`hermes_cli/security_audit.py`, and their upstream test suites.

The existing fail-closed behavior and tests are preserved; existing redaction patterns and
file-write refusals are unchanged when no new option/config is used.

## Implemented

### Remaining redaction passes (`crates/tools/src/redact/`)

- **Control-character / ANSI CSI split tokens** (`control_split.rs`): a shadow copy strips
  control/zero-width bytes and complete CSI/SS2/SS3/cursor escape sequences; built-in prefix
  tokens split by them (`sk-…\x1b…`, `ghp_…\u200b…`, `\x1b[32msk-…`) are matched and the
  original span is masked, preserving colour codes and adjacent lines. Glued identifiers
  (`backup-sk-\x1blearn-model-weights-final`, env-dump lines) stay readable; newline-split tokens
  mask both fragments; complete tokens before newlines do not swallow the next line. Shared with
  `provider_tokens::mask`, which handles overlapping/swallowed prefix runs.
- **Webapp sign-in links and Signal/E.164 phone numbers** (`text.rs`, `egress.rs`):
  `hermes-session=<token>` and `/webapp/launch#ticket=<token>` credentials mask without touching
  code that builds links; E.164 phones mask to `+49****6789` style (2/4-digit head/tail by
  length), with version suffixes (`python-3.14.7+20260901-linux-x64`) untouched.
  `RedactOptions::keep_phone_numbers` / `redact_for_egress(..., keep_phone_numbers)` opt out for
  the profile `security.redact_phone_numbers: false` policy.
- **Telegram escape boundaries** (`text.rs`): boundary captures now cover `\n`, `\r`, `\t`,
  `\uXXXX`, `\UXXXXXXXX`, `%XX`, raw and escaped ANSI CSI, JSON/repr-escaped newlines and
  `bot<id>:<token>` forms. Encoded identifier characters (`\u0061`, `%41`, Arabic-Indic digits)
  are rejected as boundaries; business identities ending in digit runs (`…:job-a12345678:q-…`)
  stay intact; long digit runs scan linearly.
- **Azure connection-string keys** (`text.rs`): `AccountKey=`, `SharedAccessKey=` and
  `SharedAccessSignature=` (including SAS `sv=…&sig=…` tails stopping at `)`/`,`/`&foo=`) mask
  in normal, file-read (non-reusable sentinel) and terminal paths. Spaced
  `AccountKey = <16+ base64 with digit>` matches while source identifiers
  (`this.accountKey = settings.StorageAccountKey`) remain byte-identical.
- **Secret-reader / Helm references** (`references.rs`): `is_reference_value` /
  `reference_at` accept env/shell references, `$(cat/op read/gh auth token/vault kv get/...)`
  secret readers with bounded path-like arguments, Helm/Jinja template paths and docs
  placeholders, while rejecting literal-looking substitutions and template literals. Used by
  raw headers, curl `-H`, inline log headers, authorization values, YAML scalars and
  `redact_headers` in `redact.rs`.
- **Assignment/header depth**: ported labelled field dumps (`field password: CONCEALED = "v"`),
  cookie assignments (`cookie=`, `*_COOKIE=`), dotted/anchored config (`spring.datasource.password=`),
  JSON escaped-depth fields and affixed keys, JSON/curl/raw secret-header and Cookie headers,
  AWS `credential_process` exemption spans, NPM reference-only exemptions, `.pgpass`
  tightening against compact JSON false positives, quoted YAML templates, quoted flag
  values, `key_material`/qualified-key handling, and `***<cleartext>` marker rejection.
- **`file_read` / `code_file` / `secret_file` mode distinctions**: `file_read` implies
  `code_file` unless `secret_file=true`; `secret_file` always wins, re-enables assignment passes
  with non-reusable sentinels when `file_read=true`, and runs credential-store passes. Source
  fixtures/brace templates stay intact under `code_file`; assignments and Python repr fields are
  skipped; flags/connection strings still run. `redact_terminal_output`,
  `redact_code_output`, `redact_derived_text` and `redact_for_egress` expose upstream policy on
  top of the public `RedactOptions` surface.

### Registries and policy helpers (`crates/config/src/vault/mod.rs`, `vault/items.rs`, `secret_sources/mod.rs`)

- Exact-value registry forms are scoped by profile and publisher origin; secret-source publish
  replaces that origin (empty = revoke, so removed/disabled sources stop masking), bounded to 64
  forms per scope/origin. Registered forms include raw, trimmed, JSON-escaped, newline-stripped
  joins and bare base64 PEM body lines from raw or JSON-embedded `private_key` values.
  `redact_sensitive_text` scrubs active-profile values first (legacy union when no profile is
  activated); `redact_registered_values_for(scope, text)` / `secret_source_values_for(scope)`
  expose scoped behavior. Autofill vault items register their secret values when resolved/filled
  (including preview fills and browser fills), while metadata listings never decrypt or register
  values.
- `is_secret_file_path` matches upstream `_is_secret_file_arg` (`$HERMES_HOME/`, `${HOME}/`,
  unresolved `$` rejection, Windows/APFS case folding, `.aws/credentials|config`, Hermes home
  `config.yaml` and backup copies).
- **Secret redaction/refusal**: `read_file` refuses project `.env*` files with the upstream
  secret-bearing environment message and refuses Hermes credential files/directories
  (`auth.json`, `vault/`, `webapp/`, `mcp-tokens/`, `browser-profile/`, `pairing/`, session
  stores, secret caches, `skills/.hub`) even when a workspace root is a profile directory.
  `search_files` filters read-blocked entries. `media::credential_read_block` is unchanged.
- **Permission rules**: `write_file::protected_instruction_refusal` honors
  `security.protected_instruction_files` and `security.protected_instruction_extra_patterns`
  with NFC/APFS-style folding, wired into dispatcher preflight for `write_file` and `patch`
  (standard protected basenames remain unconditionally denied fail-closed).
- **Terminal/log surfaces**: foreground/background terminal output and spill files use
  `redact_terminal_output` with command-aware env-dump/secret-file classification; gateway/CLI
  logs use forced redaction plus strict log-URL masking; debug shares and session-search derived
  text use the derived/forced scrub.

### Security/CLI checks

- `security audit` parses every exact pin in `pyproject.toml` dependency/optional-dependency
  arrays and chunks OSV batch queries at 1000 like upstream (injectable loopback endpoints and
  existing tests preserved).
- **Startup security posture** (`crates/config/src/security_posture.rs`, moved from the CLI
  crate, port of `hermes_cli/security_audit_startup.py`): advisory checks for effective uid 0
  (safe `rustix` uid lookup on Unix, always off on Windows), last-wins `PasswordAuthentication`
  in `sshd_config` + sorted `sshd_config.d/*.conf`, container detection (`/.dockerenv`,
  `HERMES_DESKTOP_CHILD_PID`, `/proc/1/cgroup`) with `/proc/mounts` longest-mountpoint
  persistent-volume classification, and network-accessible `platforms.api_server` without
  `extra.key`/`API_SERVER_KEY` (loopback literals incl. IPv4-mapped IPv6 stay local; DNS failure
  fails closed). Pure inputs/evaluator are deterministic for tests. Wired into `hermes doctor`
  (new `◆ Security Posture` section, warnings are advisories and never add doctor failures),
  `hermes security audit` (human warnings plus `posture_warnings` in every JSON report,
  including when no supply-chain components are discovered), CLI chat startup, ACP server
  startup (both log to `agent.log` through the redacting CLI log sink) and the TUI entry point
  with `--profile-root` (`log_startup_security_warnings_to_agent_log`).
- **`approvals test` permanent grants**: a new read-only
  `hermes_sqlite::read_permanent_approvals(root)` queries an existing `sessions.sqlite3`
  without creating the database/table and tolerates a missing store/table. `approvals test`
  consults both config `command_allowlist` and imported `command_allowlist` / saved `terminal`
  rows from the profile approval store after the hardline/deny/yolo guards (matching the runtime
  terminal grant filter), with hardline/user-deny/scan-incomplete rules unchanged.
- **Remaining redaction surface**:
  - SendGrid `SG.<id>.<secret>` and bare `SG.<22+ id>` keys mask (two/three segments) while
    `SG.rebound_binding_fields(`, snake/UPPER_SNAKE aliases and calls stay byte-identical.
  - Normal CLI flag parsing fixes single-dash closers (`run(a)-token` stays prose,
    `run(a)--token=x` masks), keeps flag/placeholder/source guards, and adds quoted argv list
    items (`['-token', 'x']`, `["docker", "login", "-p", "x"]`) without touching option tables
    or dict values. Quoted flag values now follow upstream `_QUOTED_FLAG_VALUE`: double/single
    quotes may span newlines and honour `\"`/`\\` escapes and shell `'\''` splices, an
    unterminated quote masks through the end of its line (preserving the next line), and
    `docker login -p` uses the same grammar.
  - Curl header/continuation shapes: quoted `-H`/`--header` header arguments split into
    double/single-quote patterns with shell line continuations (`-H \\\n  "x-api-key: …"`,
    escaped newlines inside values, apostrophes inside double quotes), unquoted `-H name:value`
    arguments mask through the shared header pass, raw header lines that are the continued
    argument of a curl `-H` are skipped by the raw-line pass so syntax stays consistent, and
    Cookie/Set-Cookie curl arguments use the same continuation-aware grammar.
  - `hermes_tools::redact::redact_debug_support_text` ports
    `hermes_cli/debug_redaction.py`: forced strict redaction, raw + percent-encoded/double-encoded
    credential URL params (bounded 4 passes), quoted/bare headers, secret flag `=`/operand forms,
    quoted `--header` argv tuples, free-text Bearer/Basic credentials (keeping RFC challenges),
    `[REDACTED_EMAIL]` with systemd template exclusions, optional char cap, and fail-closed
    `[redaction-unavailable]`. `hermes debug share` uses it for its local/remote log scrub.
  - **Plugin-registered redaction patterns** (`crates/tools/src/redact/plugin_patterns.rs`):
    source-keyed additive registry with upstream validation (compiling regex, >=2 literal prefix
    chars, no top-level alternation, no nested unbounded repeats, duplicate/builtin skip),
    trailing per-pattern guard, lookahead compatibility via a post-match suffix regex, head/tail
    mask in normal output and `«redacted:<prefix>…»` on file reads, plus an unload seam. The
    external Python worker exposes `ctx.register_redaction_patterns` and `ctx.redact_text` via
    host calls (`PluginHost` registers patterns keyed by plugin key). A host-owned fallback seam
    (`PluginPatternFallbackMatcher` / `set_plugin_redaction_fallback`, default unset) can handle
    plugin regexes using Python-only constructs Rust's `regex` crate cannot compile
    (backreferences, non-trailing/negative lookaround, atomic groups, possessive quantifiers)
    when a bridge injects a bounded span matcher; without a fallback they remain rejected, and
    malformed patterns stay rejected even with a fallback installed. Masks validate/clamp
    fallback spans and bound match counts.
  - **Profile redaction policy** (`crates/config/src/redaction.rs`): resolves
    `HERMES_REDACT_SECRETS` (profile `.env`/process env first) over `security.redact_secrets`
    plus `security.redact_phone_numbers` per profile root; `RedactOptions::redact_enabled` gates
    non-forced shape passes while keeping registered vault/secret-source exact-value scrubbing
    and strict log URLs. Both `hermes logs` (agent.log) and gateway `logging::append`
    (gateway.log) apply the active profile root's own policy (`security.redact_secrets: false`
    opt-out, profile `.env` override), giving routed profiles independent log policies.
  - **Dashboard auth audit depth**: UTC RFC3339 timestamps, bounded `log_with_limits` seam,
    nested value bounding/token-key dropping (top-level and nested token-like keys),
    pre-append cap-crossing rotation with three bounded backups, and `session_verify_failure`
    audit rows alongside `session_rejected` for expired/unverifiable cookie sessions. The login
    rate limiter exposes an injectable-clock `login_rate_limited_at` seam, shares one bucket for
    empty client IPs, expires attempts on the sliding window, and caps buckets by evicting the
    least-recently-active bucket. A token-provider route seam
    (`DashboardState::register_token_route` / `register_token_provider`) checks exact opt-in
    paths, stacks providers with first-match wins (internal provider bugs skipped, unreachable
    providers yield 503 only if none accepts), and audits `token_auth_success` /
    `token_auth_failure` without credentials. `/api/status` advertises `peer_access` contract 1
    while a registered provider supports peer passes.
  - **Drain service credential** (`crates/gateway/src/api_server/dashboard/drain_auth.rs`, port
    of `plugins/dashboard_auth/drain`): `HERMES_DASHBOARD_DRAIN_SECRET` plus
    `dashboard.drain_auth.scope` / `min_secret_chars` resolve a non-interactive
    `DashboardTokenProvider` with upstream's fail-closed strength gate (length, >=16 distinct
    chars, >=128 Shannon bits; rejection text never echoes the secret), constant-time bearer
    verify and `drain-control` principal with the configured scope. Registration opts the exact
    `/api/gateway/drain` path into the token route seam at dashboard startup; an absent/weak
    secret or a token on any other route leaves behavior unchanged, and `token_auth_*` audited
    rows never include the bearer.
  - **General dashboard-auth provider registry seam**
    (`crates/gateway/src/api_server/dashboard/auth_registry.rs`, port of upstream
    `hermes_cli/dashboard_auth/registry.py` core): named provider registry with global plus
    per-scope overlays (scope keys normalized/trimmed), exact names with duplicate rejection in
    the effective merged layer, registration-ordered listings, host-owned global upsert
    (`register_global_provider`) that replaces in place and stale-handle-safe
    `unregister_global_provider` (`Arc::ptr_eq`), and capability filters (`supports_token`,
    `supports_peer_pass`, `supports_session`, `interactive_login` plus `display_name`) on the
    provider trait. `DashboardState` exposes the registry registration/lookup/list/unregister
    methods and the existing token-auth gate and `/api/peer` pass verification now consume
    `list_token_providers` / `list_peer_pass_providers`; legacy `register_token_provider` /
    `clear_token_providers` remain as global-upsert/clear wrappers.
  - **Peer-pass routes and audit** (`crates/gateway/src/api_server/dashboard/peer.rs`, port of
    `hermes_cli/dashboard_auth/peer_pass.py` + `hermes_cli/web_routers/peer.py`): `/api/peer/...`
    is owned by peer-pass verification (cookies, deployment tokens and native tickets never open
    it; no `supports_peer_pass` provider answers 404 `peer_access_unavailable`; bearer passes
    stack across providers with first match, later accept beats an earlier outage, internal
    errors skipped, outage 503; audits `token_auth_failure` with `no_peer_pass`/
    `peer_pass_rejected`/`provider_unreachable`/`insufficient_scope`). The upstream method/path
    permission table (`agents:message` vs `agents:control`, control includes messaging) gates
    forwarded requests; unknown/outside-table paths, traversal segments, empty segments and
    control characters answer 404, encoded slashes stay in one segment and are re-quoted
    upstream, and the checked query is re-encoded before forwarding. Messaging passes are
    restricted to the canonical Bot Chat (exact-title listing, create, session/run lookup
    preflights) and to the plain-text fields `hermes peer` sends; turns credit the verified pass
    holder as `author.id = provider:principal` while keeping display name/bot/hops. Caller
    credentials/provenance/origin/forwarding headers are dropped, `X-Hermes-Session-Key` and its
    response header are control-only, the agent's own key is attached only by the loopback
    forwarder, and response headers are allowlisted. Control actions write `peer_control` audit
    rows (principal, provider, method, path, profile, status, ip), including 502 dropped-request
    rows. The forwarder is an injectable `PeerGatewayForwarder` seam with a reqwest loopback
    default; buffered response bodies are adapted to the gateway's single-listener architecture
    (streaming SSE relay and multiplexed remote-profile listeners remain gaps).
  - **Profile redaction policy** (`crates/config/src/redaction.rs`): resolves
    `HERMES_REDACT_SECRETS` (profile `.env`/process env first) over `security.redact_secrets`
    plus `security.redact_phone_numbers` per profile root; `RedactOptions::redact_enabled` gates
    non-forced shape passes while keeping registered vault/secret-source exact-value scrubbing
    and strict log URLs. Both `hermes logs` (agent.log) and gateway `logging::append`
    (gateway.log) apply the active profile root's own policy (`security.redact_secrets: false`
    opt-out, profile `.env` override), giving routed profiles independent log policies. A
    bounded per-profile `RedactionPolicyCache` (`for_profile_cached`, injectable loader, 64-entry
    LRU eviction) keys the resolved policy by profile root plus `config.yaml`/`.env` metadata
    (mtime + length) stamps, so repeated routed-profile log writes reuse the last resolution and
    config/env edits invalidate it on the next write.
  - **Approval-display and structured redaction hardening**:
    `redact_approval_display` / `sanitize_command_for_display`
    (`crates/tools/src/redact/approval.rs`, port of `agent/redact_approval_display.py`) escape
    controls/format/private-use/separator/blank glyphs, collapse 4+ repeated hidden glyphs and
    padding/blank-line runs while preserving indentation, and have a lighter prose mode. Gateway
    approval text/cards and dashboard/RPC approval events render redacted + sanitized command and
    description copies while execution keeps the raw command.
    `redact_structured` (`crates/tools/src/redact/structured.rs`, port of
    `agent/redact_structured.py`) walks JSON-shaped values with key context, reaches a fixed
    point of forced redaction, falls back to a hard mask, then a content-free
    `[redaction-unverified]` sentinel; mapping keys are scrubbed too.
  - **Pre-truncation capture redaction** (`crates/tools/src/terminal.rs`,
    `crates/config/src/vault/exact_stream.rs`, `crates/exec/src/{capture,registry}.rs`):
    terminal capture is ANSI-stripped and redacted before the 40/60 head/tail cut; the ported
    `ExactValueStreamScrubber` masks registered exact values chunk-by-chunk while holding back
    a partial value prefix until the next chunk or flush. The exec foreground `Collector` scrubs
    before its 80k/120k head/tail split and spill tee, and background `Process` append masks
    before the rolling 200k buffer cut and flushes on exit, so a secret split across chunks or
    the final truncation boundary is never emitted as unmatchable fragments.
  - **Plugin host capability probing and unload cleanup** (`crates/tools/src/plugins/`):
    `ctx.has_capability` probes host config (`granted_capabilities`, deprecated legacy
    `allow_*` paths, bundled `tools.override` trust; unknown/error fail closed);
    `ctx.redact_text` now applies `file_read` + `secret_file` + strict URL-credential options like
    upstream and fails closed to `[redaction-unavailable]` on host errors. `PluginHost::unload_plugin`
    runs worker `on_unload` callbacks, drops all host registrations and removes that plugin's
    redaction patterns; plugin reloads/restarts and shutdown also clear stale patterns before
    re-registering.
  - **Startup posture logging** (`crates/config/src/security_posture.rs`): once-per-process
    `log_startup_security_warnings`/`emit_startup_warnings` (force override for tests) wired
    into gateway boot through `gateway.log` warnings, CLI chat and ACP startup through
    `agent.log`/`errors.log` redacting sink, and the TUI `--profile-root` entry point, without
    blocking startup.
  - **Static plugin isolation audit** (`crates/tools/src/plugins/isolation.rs`, port of
    `hermes_cli/plugin_isolation_audit.py`): host/in_process/portable verdict without importing
    code, manifest `kind: platform`, dashboard streaming markers vs buffered note, Hermes-module
    import aliases, monkeypatch writes/setattr, direct registry calls (with model-provider
    `register_provider` exemption), unsupported/skipped ctx methods and degraded hooks,
    model-provider `create_client`, deduped reasons/notes and `ctx_methods`. Wired into
    `hermes plugins validate` JSON (`isolation` object instead of `null`) and text output
    (informational, never fails validation).
  - Existing `hooks list|test|revoke|doctor` and `approvals suggest` coverage was re-inspected:
    existing output/consent/fail-closed behavior already matches upstream, so no changes were
    required there.

## Tests

- `crates/tools/tests/redaction_security.rs` (20 deterministic tests): adds SendGrid masks/code
  aliases, upstream CLI flag/prose source guards, multiline/escaped/shell-spliced/unterminated
  flag values and curl continuation/unquoted/escaped-newline header shapes, plus quoted argv
  lists, strict debug/support email/header/URL/argv scrubbing, and the prior control-split,
  Webapp/phone opt-out, Telegram escapes/identity, Azure/SAS, header references/JSON,
  modes/credential stores, cookie/field-dump/leak shapes, dotted/nested JSON, weak vs strong
  keys, egress/log/derived scrubs, read-file refusals, terminal policy and protected instruction
  patterns.
- Unit tests in `crates/tools/src/redact/{references,control_split,egress,debug,plugin_patterns,approval,structured}.rs`
  (debug strict cases; plugin registry validation/lookahead/reset/builtin dedupe; plugin fallback
  seam acceptance/masking/file-read sentinel/malformed-regex rejection; approval hidden
  glyph/padding/blank-line/prose/secret cases; structured fixed-point/hard-fallback/sentinel
  cases), `crates/tools/src/plugins/isolation.rs` (portable/host/in_process, unsupported ctx,
  registry calls, monkeypatch/setattr, platform/dashboard/model-provider cases),
  `crates/tools/tests/plugins_host.rs` (worker `has_capability`, upstream `redact_text` options,
  unload pattern cleanup), `crates/config/src/{vault,redaction}.rs` (scoped exact values, env/config
  precedence), `crates/cli/src/{security_posture,logs_cmd}.rs` (root/sshd/mount/network evaluators,
  startup warning idempotency and per-profile log opt-out/URL strictness),
  `crates/gateway/src/api_server/dashboard/{audit.rs,tests.rs,auth_depth_tests.rs,auth_registry.rs}`
  (nested token-key dropping, UTC timestamp, cap-crossing rotation, three backups,
  injectable-clock login rate limiter, drain provider loopback token route/audit test, named
  provider registry duplicate/scope/capability/global upsert/stale-handle unregister tests),
  `drain_auth.rs` (strength gate/config knobs/constant-time provider/registration),
  `peer.rs` + `peer_tests.rs` (path/query parsing, route table, Bot Chat/fields/author rules,
  auth outcomes, profiles, header/response filtering, control audit rows, forwarder errors),
  and `crates/config/src/redaction.rs` (cache reuse/invalidation/eviction).
- CLI integration tests: `security_cli` (posture warnings in JSON/text), `doctor_cli`
  (posture advisories keep doctor passing), `approvals_test` (imported `command_allowlist` and
  saved `terminal` store grants, no store creation on read-only dry-run, hardline unchanged),
  `plugins_cli_depth` (validate isolation JSON).
- Existing suites re-run: `hermes-tools` lib + all integration tests, `hermes-config --lib`,
  CLI `approvals_test`, `hooks_cli`, `security_cli`, `secrets_vault_cli`,
  `secret_sources_cli`, `logs_cli`, `debug_cli`, `terminal`, `config_cli`, `plugins_cli_depth`.

## Remaining gaps

- The full upstream header/flag regex edge surface beyond the ported cases (archive/attachment
  specific labelled field shapes beyond `field` dumps) remains beyond this bounded slice.
  Unterminated/multiline/shell-spliced quoted flag values and curl continuation/unquoted/escaped
  header shapes are now ported. Plugin patterns using Python-only regex constructs are accepted
  only when a host injects a `PluginPatternFallbackMatcher` through
  `set_plugin_redaction_fallback`; no built-in Python-regex bridge is wired into the worker or
  host by default, so arbitrary lookaround/backreference patterns remain rejected unless an
  embedding host/test supplies that seam.
- Routed-profile logging policies are resolved per root on write/append for both `agent.log` and
  gateway logs through a metadata-stamped LRU policy cache; detached gateway stdio / ACP logs
  remain forced-redacted.
- Dashboard auth registers the production `drain-secret` token provider and the exact
  `/api/gateway/drain` token route, and `/api/peer/...` implements peer-pass verification,
  permission/Bot-Chat/body scoping, header filtering and `peer_control` audit rows behind an
  injectable forwarder. The named/scoped dashboard-auth provider registry seam is ported
  (`auth_registry.rs`) and backs token/peer provider lookups. Remaining dashboard-auth gaps: the
  registry is not yet wired to the Python plugin context/worker (`register_dashboard_auth_provider`
  remains unsupported there) or live OAuth/session provider adaptation, the default peer forwarder
  buffers response bodies (SSE streaming relay is not ported) and resolves only the served
  single-profile listener (multiplexed `/p/<profile>` loopback targets answer `profile_unknown`),
  and native-app PKCE flow (`native_*`) events remain partial (`session_verify_failure`,
  refresh/logout/login/login_failure, session_rejected, ws_ticket_* and ops/env reveal audit rows
  are present).
- Startup security posture checks are surfaced by `doctor`/`security audit` and logged at
  gateway boot, CLI chat startup, ACP startup and TUI `--profile-root` startup; short-lived
  commands intentionally do not run/log the startup audit, and the Python venv scan stays not
  applicable to the standalone Rust binary.
- Plugin static isolation audit is line-based (no Python AST): it is conservative for the
  documented rules, may miss non-`ctx` aliases or unusual multiline expressions, and does not
  flag unparseable Python files the way upstream's `SyntaxError` note does. Python worker
  `ctx.has_capability` probing and plugin unload/reload redaction-pattern cleanup are ported;
  plugin provider objects are still bounded worker-side descriptors without live class/ABC
  adaptation, and the host still has no full in-process Python plugin runtime.
- Startup security posture warnings are logged once on gateway boot, CLI chat, ACP and TUI
  startup, plus surfaced by `doctor`/`security audit`; the exact upstream logger name/format is
  not used for stderr verbosity routing.
- Protected-instruction writes remain hard-denied/extra-pattern denied rather than prompting per
  operation; ordinary workspace writes stay fail-closed as in the prior slice.
