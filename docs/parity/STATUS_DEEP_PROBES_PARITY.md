# `hermes status --full/--deep` probes and platform connections — parity notes

Upstream reference: pinned checkout `403e2102` (`hermes_cli/status.py`, `hermes_cli/status_auth.py`).
Rust implementation: `crates/cli/src/status_cmd.rs` and `crates/cli/src/status_probes.rs`.

This slice extends the existing summary and full report with the previously open status gaps:
the Nous Tool Gateway section, configured platform connection probes and bounded active
connectivity probes. It does not touch `PORT_SPEC`.

## Implemented

- **Local/full report (`--full`)**:
  - `◆ Nous Tool Gateway` derives the Nous Portal login state from `auth.json`, `TOOL_GATEWAY_USER_TOKEN`,
    `NOUS_API_KEY`, guest connector tokens and the provider credential pool without network I/O;
    lists managed tool selections (`web`, `image_gen`, `video_gen`, `tts`, `stt`, `browser`) from
    config; and marks the gateway as "not probed (run `hermes status --deep`)".
- **Deep probes (`--deep`, which implies the full report)**:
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
  pool-backed platform credentials, pending-runner timeout bound, and a loopback HTTP server
  driving `HttpRunner` through OpenRouter, Portal and Telegram probes with secret redaction.
- `status_cli::{full_status_reports_local_nous_tool_gateway_state_without_secrets,
  deep_status_uses_bounded_loopback_probes_for_nous_openrouter_and_platforms}` cover the CLI
  output and loopback behavior end to end without external network access.

## Remaining gaps

- `hermes status` still does not port upstream's `◆ Messaging Platforms` gateway verdict rows,
  API-key-provider detail rows (e.g. live LM Studio probe), the footer, config drift checks,
  OAuth provider detail rows or plugin-registered platform/terminal probes. PID/lock liveness
  remains outside this slice.
- Platform probes cover only the four platforms with a bounded HTTP check here; other platform
  plugins stay skipped rows.
- `--deep` probes are sequential (no parallel fan-out).
