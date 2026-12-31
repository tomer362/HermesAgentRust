# `hermes status --full/--deep` probes and platform connections — parity notes

Upstream reference: pinned checkout `403e2102` (`hermes_cli/status.py`, `hermes_cli/status_auth.py`).
Rust implementation: `crates/cli/src/status_cmd.rs` and `crates/cli/src/status_probes.rs`.

This slice extends the existing summary and full report with the previously open status gaps:
the Nous Tool Gateway section, configured platform connection probes and bounded active
connectivity probes. It does not touch `PORT_SPEC`.

## Implemented

- **Local/full report (`--full`)**:
  - `◆ Gateway Service` renders the profile gateway service snapshot (`Status` running/stopped,
    `Manager` launchd/systemd/s6/Windows/manual, `PID(s)`, and `Service: installed but stopped` /
    `installed but not managing the current running gateway`) from the pid file and installed
    service definition (`crates/cli/src/status_gateway.rs`); host reads are fail-soft and render
    pure rows testable without a service manager.
  - The summary and full `Messaging Platforms` verdicts share one connected-platform list that
    honors an explicit `platforms.<name>.enabled: false` even when its env credentials exist.
  - `◆ Nous Tool Gateway` derives the Nous Portal login state from `auth.json`, `TOOL_GATEWAY_USER_TOKEN`,
    `NOUS_API_KEY`, guest connector tokens and the provider credential pool without network I/O;
    lists managed tool selections (`web`, `image_gen`, `video_gen`, `tts`, `stt`, `browser`) from
    config; and marks the gateway as "not probed (run `hermes status --deep`)".
  - `◆ Auth Providers` renders `OpenAI Codex`, `Qwen OAuth`, `MiniMax OAuth`, `xAI OAuth` and
    `Nous Portal` login rows with read-only detail lines (`Auth file:`, `Refreshed:`, `Portal
    URL:`, `Access exp:`, `Key exp:`, `Refresh:`, MiniMax `Region:` and logged-out `Error:`),
    never printing credential values or tokens.
  - `◆ API-Key Providers` lists `Z.AI / GLM`, `Kimi / Moonshot`, `StepFun Step Plan`, `MiniMax`,
    `MiniMax (China)` and `DeepInfra` configured/not-configured rows (env or credential pool).
    When LM Studio is the effective provider, the `LM Studio` row probes its native
    `/api/v1/models` endpoint through the existing bounded `ProbeRunner` seam (base from
    `model.base_url` -> `LM_BASE_URL` -> `http://127.0.0.1:1234/v1`, 1.5s cap): reachable with
    model count (including `0 model(s)`), auth rejected on 401/403 (`set LM_API_KEY`), or
    unreachable; no token or transport secret is rendered.
  - `◆ Messaging Platforms` lists every port platform sorted by label with the gateway verdict
    (`✓ configured` / `✗ not configured`) and `(home: <chat_id>)` when
    `platforms.<name>.home_channel.chat_id` is set; the one-screen summary line is unchanged.
  - The full report ends with the upstream dim footer (`Run 'hermes doctor' ...`,
    `Run 'hermes setup' ...`).
- **Deep probes (`--deep`, which implies the full report)**:
  - `◆ API-Key Providers` additionally probes each configured non-LM-Studio row (Z.AI/GLM, Kimi,
    StepFun, MiniMax, DeepInfra) against its `/models` endpoint with `GLM_BASE_URL`,
    `KIMI_BASE_URL`, `STEPFUN_BASE_URL`, `MINIMAX_BASE_URL`, `DEEPINFRA_BASE_URL` overrides;
    MiniMax China reports `configured (key present)` without a health call. Reachable, invalid
    API key, access denied, HTTP error and transport rows are redacted and bounded by the same
    `ProbeRunner` timeout. Unconfigured rows and `--full` output keep the existing copy.
  - `◆ OAuth Refresh Probes` renders read-only token expiry/refresh-token readiness for Codex,
    Qwen, MiniMax, xAI and Nous from `auth.json`/pool state, including expired-with-refresh and
    Nous grant-expiring warnings; it never swaps a refresh token or rewrites `auth.json`.
  - `OpenRouter:` calls the model-list endpoint with the configured key (env or pool) and reports
    `no key configured`, `reachable`, `error (HTTP N)` or a redacted error.
  - `◆ Nous Tool Gateway`: probes the Portal account endpoint (`/api/oauth/account`) with the
    resolved bearer token and reports entitlement (`available`, `not enabled`, `authentication
    rejected`, or a redacted transport error).
  - `◆ Platform Connections`: one bounded probe per configured platform that has a supported
    live check — Telegram (`getMe`), Discord (`users/@me`), Slack (`auth.test`), Matrix
    (`whoami`). Platforms without a live probe remain visible as skipped rows. Missing
    credentials and unset homeservers render warnings instead of failing the command.
  - Existing deep store checks (`Session store`, `Cron store`, `Port 18789`) remain unchanged.
- **Injectable seam (`crates/cli/src/status_probes.rs`)**:
  - `ProbeRunner` trait takes a `ProbeRequest`/timeout and returns `ProbeResponse` or a
    classified `ProbeError` (`Timeout`, `Transport`, `Request`). `HttpRunner` is the production
    bounded `reqwest` implementation (capped response body, connect/total timeout); tests use a
    scripted fake runner, a pending runner and a loopback TCP server.
  - Every probe runs under `execute_bounded` (`tokio::time::timeout`) and a configurable timeout
    clamped to `0.5..=15s` (`HERMES_STATUS_PROBE_TIMEOUT`, default `5s`).
  - Endpoint overrides for tests/staging live in the profile environment or process env:
    `HERMES_STATUS_OPENROUTER_URL`, `HERMES_PORTAL_BASE_URL` / `NOUS_PORTAL_BASE_URL`,
    `TELEGRAM_BASE_URL`, `DISCORD_API_BASE`, `SLACK_API_BASE_URL`, `MATRIX_HOMESERVER`.
- **Redaction and bounds**:
  - Every probe error/detail passes through token replacement plus
    `hermes_tools::redact::redact_sensitive_text` / `redact_log_urls`, collapses whitespace and is
    capped at 160 characters before reaching `status` output. Probe rows never render request URLs
    or headers; URL-embedded tokens (Telegram bot tokens) are removed from transport errors.
  - Requests do not carry secret values in the rendered report, and deep probes run sequentially
    with one hard deadline each.

## Tests

- `status_probes::tests`: timeout clamp bounds, platform probes via fake runner (requests,
  statuses, missing rows, redaction), transport/timeout classification and 160-char truncation,
  OpenRouter statuses and missing key, local Nous state / guest token / explicit gateway token,
  gateway entitlement statuses and 401 handling, local-vs-deep report seam, config-backed and
  pool-backed platform credentials, pending-runner timeout bound, LM Studio probe rows
  (reachable/embedding-filtered, empty-listing reachable, auth rejected, timeout/unreachable,
  bearer header, secret redaction), and a loopback HTTP server driving `HttpRunner` through
  OpenRouter, Portal and Telegram probes with secret redaction.
- `status_cli::{full_status_reports_local_nous_tool_gateway_state_without_secrets,
  deep_status_uses_bounded_loopback_probes_for_nous_openrouter_and_platforms,
  full_status_reports_apikey_providers_messaging_verdicts_oauth_details_and_footer,
  full_status_probes_lmstudio_via_bounded_loopback_request_when_active}` cover the CLI output
  and loopback behavior end to end without external network access.

## Remaining gaps

- `hermes status` still does not port upstream's multiplexer served-profile ingress URLs, full
  plugin-registered platform/terminal discovery beyond the built-in platform table, or PID/lock
  liveness beyond the pid-file fingerprint check; doctor `--live` API-connectivity probes (as
  opposed to the status `--deep` provider probes above) remain doctor territory.
- Platform connection probes cover only the four platforms with a bounded HTTP check here; other
  platform plugins stay skipped rows, and gateway connected-platform snapshots derive from
  env/config enablement rather than a live gateway process snapshot.
- `--deep` probes are sequential (no parallel fan-out).

## Related doctor config drift checks

`hermes doctor`'s existing config drift pass now also mirrors upstream
`doctor_config._drift_deprecations` (warn-only deprecated config keys under `display`/`delegation`/
`compression` and on-disk `.env` names `HERMES_TOOL_PROGRESS`, `HERMES_TOOL_PROGRESS_MODE`,
`TERMINAL_CWD`, `MESSAGING_CWD`, `QQ_HOME_CHANNEL`, `QQ_HOME_CHANNEL_NAME`) and
`_drift_legacy_custom_providers` (legacy `custom_providers` entries without a matching
`providers:` endpoint twin). Both report warnings/hints without appending blocking issues or
auto-migrating, and healthy profiles print `No deprecated config keys or env vars`.

## Depth 2 extension

See `AGENT_CORE_REMAINDER_DEPTH2_PARITY.md` for the injectable egress `EgressProbe` seam and proxy-sources registry/config/bootstrap/reload implementation.
