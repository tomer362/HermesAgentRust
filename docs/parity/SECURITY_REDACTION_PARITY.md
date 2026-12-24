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

### Registries and policy helpers (`crates/config/src/vault.rs`, `secret_sources/mod.rs`)

- Exact-value registry forms are scoped by profile and publisher origin; secret-source publish
  replaces that origin (empty = revoke, so removed/disabled sources stop masking), bounded to 64
  forms per scope/origin. Registered forms include raw, trimmed, JSON-escaped, newline-stripped
  joins and bare base64 PEM body lines from raw or JSON-embedded `private_key` values.
  `redact_sensitive_text` scrubs active-profile values first (legacy union when no profile is
  activated); `redact_registered_values_for(scope, text)` / `secret_source_values_for(scope)`
  expose scoped behavior.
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
- `hooks list|test|revoke|doctor` and `approvals suggest|test` were inspected against upstream;
  existing coverage already matches the exposed output/consent/fail-closed behavior (including
  `hooks doctor` never executing unallowlisted scripts and `hooks test` showing fail-closed
  decisions), so no additional code changes were required there.

## Tests

- `crates/tools/tests/redaction_security.rs` (16 deterministic tests): control-split
  (CSI/newline/glue/env-dump), Webapp/phone opt-out, Telegram escapes/JSON/repr/identity,
  Azure/SAS/source identifiers, header references/literals/JSON headers, mode distinctions and
  credential stores, cookie/field-dump/leak shapes, dotted/nested JSON, weak vs strong keys,
  egress/log/derived scrubs, read-file refusals, terminal policy, protected instruction patterns.
- Unit tests in `crates/tools/src/redact/{references,control_split,egress}.rs`,
  `crates/config/src/vault.rs` (scoped isolation, origin replacement, JSON-embedded PEM lines),
  and `crates/cli/src/security_cmd.rs` (pyproject arrays).
- Existing suites re-run: `hermes-tools` lib + all integration tests, `hermes-config --lib`,
  CLI `approvals_test`, `hooks_cli`, `security_cli`, `secrets_vault_cli`,
  `secret_sources_cli`, `logs_cli`, `debug_cli`, `terminal`, `config_cli`.

## Remaining gaps

- Upstream log formatter's per-routed-profile redaction policy and `security.redact_secrets`
  runtime preference gate are not modeled (Rust logging always redacts with the active scope).
- The full upstream header/flag regex surface (for example archive/attachment labelled fields
  beyond the `field` dump shape, `-H` unquoted curl continuation lines across CRLF, argv-quoted
  `--token` lists, SendGrid `SG.` keys, and plugin-registered redaction patterns) remains beyond
  this bounded slice; plugin pattern registration is not ported.
- `approvals test` remains a pure config.yaml dry-run and does not consult Rust's SQLite
  permanent-grant rows imported by `approvals import-allowlist`; the runtime terminal path does
  consult them.
- Startup security posture checks (`security_audit_startup.py`: root, sshd password auth,
  container volume mount, open API server without key) are not ported; `doctor` still reports
  supply-chain advisories only.
- Protected-instruction writes remain hard-denied/extra-pattern denied rather than prompting
  per operation; ordinary workspace writes stay fail-closed as in the prior slice.
