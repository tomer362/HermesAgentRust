# Webhook ingress/outbound + Email/SMS adapters — parity notes

This branch adds a bounded extension to the Rust gateway: authenticated generic webhook ingress,
outbound hook webhooks, and Email (IMAP/SMTP) + SMS (Twilio) platform adapters. Existing
Discord/Slack/Telegram/WhatsApp Cloud/Matrix adapters and API routes are preserved.

## Implemented

### Webhook ingress (`crates/gateway/src/webhook.rs`, `webhook/filters.rs`, `webhook/coalesce.rs`)
- Platform adapter `webhook` registered in the built-in registry, config parsing from
  `platforms.webhook` / `WEBHOOK_*` env (host, port, global secret, routes, rate limit, body cap,
  profile root), startup validation (usable secret, `INSECURE_NO_AUTH` loopback-only, signature pin,
  `deliver_only` target/mutual exclusion, coalesce block), and `/health`.
- HTTP routes `POST /webhooks/{route}` and `POST /p/{profile}/webhooks/{route}` with body cap
  before parsing, auth-before-body/HMAC, unknown route and bad signature both answering 404,
  disabled routes 403, fixed-window per-route rate limiting after auth, JSON body with
  form-encoded fallback.
- Signature families: GitHub `X-Hub-Signature-256`, GitLab `X-Gitlab-Token`, Linear
  `linear-signature`, Svix / Standard Webhooks (`svix-*` / `webhook-*`, `whsec_` base64 key or raw
  secret, rotation entries, 300 s replay window), timestamp-bound generic V2
  (`X-Webhook-Signature-V2` + `X-Webhook-Timestamp`); body-only legacy V1 is rejected and a present
  V2 header never downgrades to V1. Constant-time comparisons.
- Route matching: `events` allowlist on `X-GitHub-Event`/`X-GitLab-Event`/payload
  `event_type`/`type`, declarative `filters` (all/any/not, dotted `payload`/`event`/`headers`
  fields, `exists`/`missing`/`equals`/`not_equals`/`contains`/`in`/`in_file`/`regex`), profile
  binding, `enabled: false`, prompt rendering (`{dot.path}`, `{event_type}`, `{__raw__}`
  truncated) and `deliver_extra` rendering.
- Idempotency cache keyed by profile+route+provider delivery id (`X-GitHub-Delivery`, `svix-id`,
  `webhook-id`, `X-Request-ID`, else UUID) with 1 h TTL; duplicates answer 200 `duplicate`.
- Per-route coalescing (`coalesce.key` bare field or brace template, `window_seconds`,
  `max_wait_seconds`): latest event wins, merged prompt carries the coalesced-event note and the
  superseded delivery ids, unresolved keys dispatch immediately, pending groups flush on
  disconnect, and failed coalesced admission releases all delivery ids.
- Deliveries create an opaque `webhook:v2:<base64url(profile,route,delivery)>` session chat id,
  store the destination (`deliver`, rendered `deliver_extra`, profile, route, mirror flag), and
  hand a `MessageEvent` into the gateway's router via the injectable `TurnRunner` pipeline.
  Responses route back through `Platform::send`, with `log` success and cross-platform delivery
  through the gateway `GatewayMessenger` (`attach_messenger`). `deliver_only` routes direct-deliver
  the rendered prompt through the same messenger (200 delivered / 502 generic error).
- Dynamic subscriptions reload from `<profile>/webhook_subscriptions.json` when the file's stat
  identity changes (len/mtime/inode/ctime cached; malformed versions keep the last good snapshot
  and are parsed once) with static routes taking precedence and invalid/blank-secret/disabled-scope
  entries skipped; dynamic `deliver` must be a string known target, and a non-string/null target is
  skipped. MCP event control envelopes are answered without an agent run: `verification` challenge
  echo, `terminated` removes the dynamic route and MCP state via the locked atomic store, `gap`
  stores the fresh cursor, unknown `type` envelopes are acknowledged/ignored, occurrences dedupe on
  `eventId` (`mcp-event:<id>`), and `{data}` prompt rendering uses the whole payload with the 32k
  truncation note. Cursor writes update `mcp_event_subscriptions.json` atomically at 0600 while
  preserving the route's grant fields (`subscription_id`, `refresh_before`, `granted_at`, `url`).
- Route scripts (`webhook/scripts.rs`): resolve under `<profile>/scripts/` (or `~/.hermes/...`,
  profile-home mapping, env expansion) with symlink/`..` escape rejection; `.sh`/`.bash` run via
  bash (Git Bash probe on Windows), other scripts via the profile's Python (managed env or
  venv), JSON payload on stdin, cwd script directory, scrubbed secret env with `HERMES_HOME`
  set, timeout (`script_timeout_seconds`, default 30 s) with process-group kill, redacted
  stdout/stderr. JSON-object stdout replaces the payload before prompt rendering; plain text is
  attached as `script_output`; non-zero exit, empty/`[SILENT]` stdout, non-object JSON, or a
  `[SILENT]`/`__hermes_ignore__` flag vetoes with `ignored reason=script`. The child env applies
  the profile's `terminal.env_passthrough` overlay resolved from its own dotenv scope (provider
  credentials and Hermes-managed vars stay refused), and Windows Python runs use the uv-venv
  seam (base interpreter + `PYTHONPATH`/`VIRTUAL_ENV` overlay + `site.addsitedir` bootstrap).
- Cron triggers (`webhook/cron.rs`): `cron_job` routes return 202
  `{status:accepted, cron_job, event, delivery_id}` immediately and run the referenced job in the
  routed profile with transient context (`This run was triggered by webhook event ...`). The CLI
  gateway installs the in-process `execute_job_for_event` runner (`cron_scheduler.rs`), which
  resolves the job ref, stamps the one-fire context through the manual-run path, claims and
  executes the full scheduler body immediately, restores the original future schedule and fails
  cleanly for unknown/ambiguous refs. Library embedders without an installed runner keep the
  queue-for-next-tick behavior. The job's own prompt/skills/delivery apply (route skills are not
  injected).
- Outbound `github_comment` delivery (`webhook/delivery.rs`): validates `repo`
  (`owner/name` charset) and positive `pr_number` before any CLI call, then runs
  `gh pr comment <n> --repo <owner/name> --body <content>` off the async loop with a 30 s
  timeout. Bare/default routes inherit the process env; `/p/<profile>/` routes drop inherited
  `GH_TOKEN`/`GITHUB_TOKEN` and read only that profile's own secret scope (fail closed). Missing
  `gh`, non-zero exits and timeouts return failures; `deliver_only` keeps the generic 502.
- `mirror_to_session` (`webhook/mirror.rs` + `hermes_sqlite::session_mirror`): opt-in
  successful cross-platform deliveries (including `deliver_only`) append
  `[Webhook delivery: <route>]\n<content>` as a user-role message into the target chat's active
  session in the routed profile's `sessions.sqlite3` (`find_session_for_origin` probes explicit
  thread, General `1`, flat `""`, then self-keyed thread across SQLite metadata plus legacy
  `gateway_routes.json`/`sessions.json`; ambiguous multi-user chats fail closed). Routes without
  opt-in never touch the target transcript, and routed profiles never mirror into another
  profile's store.
- Route secret/signature/header/filter/auth parity: Standard Webhooks `webhook-*` headers only
  commit to the Svix path when `webhook-signature` is present (GitLab's `webhook-id`/
  `webhook-timestamp` metadata no longer shadows `X-Gitlab-Token`); profile roots for scripts,
  skills, home channels, mirroring, cron triggers and GitHub tokens resolve to the routed
  profile; filter values canonicalize sorted JSON, compare numeric ints/floats equally, support
  dict-key `contains`/numeric `in`/`in_file`, and expand env/`~` in file paths. `Platform::send`
  suppresses autonomous silence markers (own first/last line, bracketed opener, code-wrapped
  marker) while still delivering mid-sentence mentions.
- Durable delivery ledger (`hermes_sqlite::SqliteWebhookLedger`): when a profile root is
  configured, delivery ids are recorded in `sessions.sqlite3` (`webhook_deliveries`, 1 h TTL,
  bounded 4096 rows) alongside the in-memory hot cache, so replay protection survives adapter
  restarts; failed admissions and undispatched coalesced batches release their durable ids so a
  retry processes again. The same ledger now persists sliding-window per-route rate-limit hits
  (`webhook_rate_hits`), pending coalescer snapshots (`webhook_coalesce`, restored/re-scheduled
  on `listen`, overdue groups dispatched immediately) and bounded admission receipts
  (`webhook_receipts` with coalesced/admitted/settled/admission_failed/cron_queued/delivered
  statuses).
- Dashboard subscription endpoints (`api_server/dashboard/webhooks.rs` sharing
  `webhook/subscriptions.rs` with `hermes webhook`): `GET /api/webhooks` (redacted summaries),
  `POST /api/webhooks` (create/replace, generic default pin, preserves existing invalid/valid
  pin on edit, secret surfaced once), `DELETE /api/webhooks/{name}`,
  `PUT /api/webhooks/{name}/enabled`, and `POST /api/webhooks/enable` (writes
  `platforms.webhook.enabled`; runs an injectable gateway-restart seam that reports
  `restart_started`/`restart_pid`/`restart_error`/`restart_busy` and `needs_restart`, with a
  detached `hermes gateway restart` process launcher outside test builds and a disabled default
  under `cfg(test)`). The CLI subscription store was moved onto the same ordered atomic
  0600/locked module.

### Outbound hook webhooks (`crates/gateway/src/webhook/outbound.rs`)
- `hooks.outbound` target parsing matching upstream rules (http(s) URL, known events only, matcher
  regex only for tool events with invalid-regex equality fallback, timeout clamped to 1–60 s,
  `secret_env` preferred over inline `secret`, malformed entries skipped).
- Payload serialization (hook event, profile, tool name/input, session id, cwd, extra fields,
  delivery id, UTC timestamp), `X-Hermes-Event` / `X-Hermes-Delivery` headers, HMAC-SHA256
  `X-Hermes-Signature-256: sha256=<hex>` when signed, redirects refused, bounded retries (second
  attempt only for transport errors/5xx; 3xx/4xx final), bounded queue (256) with one Tokio worker,
  `flush()`, `dispatch_now()`, and `HERMES_SAFE_MODE` skip.
- Wired into `hermes hooks test <event>` so configured outbound webhooks fire against the synthetic
  event payload and report per-target outcomes alongside shell hooks.
- Agent-runtime lifecycle bridge (`webhook/outbound_runtime.rs`): `OutboundWebhookHooks` is a
  runtime `TurnHooks` layer attached to CLI turns (via `memory_host`) and gateway API-server turns,
  enqueueing every valid hook event (`post_tool_call`, `pre_tool_call`, `post_llm_call`,
  `on_session_end`, …) with matchers applied. Targets parse from profile `config.yaml` with
  `secret_env` resolved through that profile's own secret scope; queued deliveries persist in
  `sessions.sqlite3` (`outbound_webhook_queue`, bounded 256 rows, no secrets stored) before entering
  the in-process worker, drain on restart, and are flushed at CLI exit via
  `flush_process_queue`/`flush_registered`.

### Email (`crates/gateway/src/email.rs`)
- Config parsing from `platforms.email` extra and `EMAIL_*` env fallbacks (address, password,
  IMAP/SMTP hosts/ports, implicit TLS / STARTTLS / plain, TLS verification, poll interval,
  skip attachments, sender-authentication requirement, `authserv_id`, max message length, profile
  root). Unknown security modes fall back to secure defaults.
- IMAP client: implicit TLS via rustls, STARTTLS upgrade, login, SELECT INBOX, UID SEARCH
  UNSEEN/ALL, bounded header preflight fetch (`BODY.PEEK[HEADER.FIELDS ...]`) before full RFC822
  fetch, UID STORE `\Seen`, graceful logout; first-connect baseline marks existing mail seen,
  seen-UID set bounded and retained across reconnect probes.
- MIME/message parsing: RFC 2047 header decoding with charset alias fallback (unknown-8bit,
  GBK/GB2312 → GB18030 via encoding_rs, Latin-1 last resort, lossy never-raising decode), RFC 2231
  parameter parsing (percent-encoded values and `*0*`/`*1*` continuations for filenames/names),
  robust single-addr-spec `From:` extraction (ASCII-only case folding, multi-address/group/
  unterminated-quote rejection), automated sender detection, plain-text preferred body with HTML
  fallback stripping, base64/quoted-printable transfer decoding, recursive nested multipart
  text/attachment extraction bounded by depth/part budgets and cached into the profile media cache
  (image/doc classification), outbound RFC 2231 filenames for non-ASCII attachments, subject
  prefix for new threads and reply-thread context.
- Sender authentication from topmost `Authentication-Results` pinned to exact `authserv_id`:
  DMARC pass aligned `header.from`, single aligned SPF pass, aligned DKIM pass; fail-closed on
  missing/untrusted/pinned headers and malformed quotes/comments. Pre-dispatch gate drops self,
  automated senders, unauthenticated senders, non-allowlisted senders and local-part-only
  allowlist matches; allow-all still requires From authentication unless explicitly relaxed.
- Polling listener (`listen` loop with cancellation), SMTP send with login (AUTH PLAIN + LOGIN
  fallback), STARTTLS/implicit TLS, threading headers (`In-Reply-To`/`References`), `Message-ID`,
  Re: subject threading, multipart attachments validated against `MediaPolicy`, 50k character
  chunking with continuation message ids, error-kind classification, fatal error codes
  (`email_missing_configuration`, `email_imap_connect_error`, `email_auth_error`,
  `email_smtp_connect_error`, `email_imap_fetch_failed`). Reconnect/fatal notification seam:
  `connect_with_reconnect(true)` restores a same-process per-profile/address seen-UID snapshot
  instead of re-marking the mailbox seen, and injected `set_fatal_error_handler` callbacks receive
  structured `FatalErrorInfo` on connect failures and mid-poll IMAP fetch failures (partial batches
  dispatch before escalation).
- Registry entry with `EMAIL_*` required env, `EMAIL_ALLOWED_USERS` / `EMAIL_ALLOW_ALL_USERS`
  authz, and delivery ledger target integration (`email:<address>`).

### SMS / Twilio (`crates/gateway/src/sms.rs`)
- Config parsing from `platforms.sms` extra and `TWILIO_*` / `SMS_*` env fallbacks (account SID,
  auth token, from number, webhook host/port/url, insecure-no-signature, injectable API base).
- Startup guards (`sms_missing_phone_number`, `sms_missing_webhook_url`), loopback HTTP listener
  with `/webhooks/twilio`, `/p/{profile}/webhooks/twilio`, `/health`, 64 KiB body cap, form
  parsing, `X-Twilio-Signature` HMAC-SHA1 validation including the default-port URL variant,
  empty-TwiML responses (403/400/413), missing From/Body ignored, self-number echo prevention,
  MessageSid replay dedupe with 24 h TTL/bounded cache, inbound `MessageEvent` with SMS source.
- Outbound Twilio REST `Messages.json` form POST with Basic auth, markdown stripping, 1600-char
  chunking with continuation ids and no resend of already delivered chunks after failure,
  success `sid`, error-kind mapping (401/403 forbidden, 404 not-found, 429 rate-limited with
  Retry-After, 5xx transient), text-only media refusal, capabilities (1600 chars).
- Registry entry + `SMS_ALLOWED_USERS` / `SMS_ALLOW_ALL_USERS` authz + delivery ledger target
  integration (`sms:<number>`).

### Gateway/CLI wiring
- `settings.rs` accepts `gateway.{email,sms,webhook}` shorthand blocks; `serve.rs` enables the
  webhook platform from `WEBHOOK_ENABLED=true` or explicit config and attaches the gateway
  messenger for webhook cross-platform response delivery.
- Registry includes `webhook`, `email`, `sms`; cron delivery target recognition includes `sms`
  and `webhook`; webhook authz bypasses the generic allowlist only for the HMAC-authenticated
  `webhook` platform source.
- `crates/cli/src/webhook_cmd.rs` already validates `email`/`sms` delivery targets and now finds
  the new registry entries.

## Tests

- Webhook: loopback HTTP + gateway router with an injectable `TurnRunner` covering auth failures
  (unknown-route 404), event/filter ignores, accepted dispatch, duplicate delivery ids, rate
  limits; coalescing latest-wins/max-wait/unresolved-key/disconnect flush; `deliver_only` to a
  recorded platform through `GatewayMessenger`; MCP verification/gap/terminated/dynamic routes;
  signature families (including GitLab unsigned preflight metadata and non-string dynamic
  targets); filter/prompt helpers (numeric equality, dict `contains`); outbound config parsing,
  signed payload shape, 4xx/5xx/3xx retry behavior, safe mode, queue flush; route script
  resolution/escapes/transform/veto/timeout shape and loopback transform+veto; cron trigger 202
  handoff context and default store queueing; `github_comment` validation, routed-profile token
  resolution, injectable runner and real fake-`gh` subprocess args/failure mapping; mirrored
  transcript rows per routed profile; durable delivery-id ledger across platform instances and
  release; silence suppression; dashboard `/api/webhooks` CRUD/pin/enable flow.
- Email: config/env parsing, address/header/body/automation helpers, DMARC/SPF/DKIM/alignment and
  topmost/authserv pinning, allowlist/self/automated/authentication gate, loopback fake IMAP +
  SMTP servers for inbound poll/dispatch/media caching, outbound threading/chunking/attachment
  policy rejection, SMTP auth failure + missing config fatal errors, polling listener shutdown,
  delivery ledger row, registry/settings parsing.
- SMS: config parsing, markdown stripping, Twilio signature + port variant, loopback webhook
  signature/dedupe/echo/size cap, insecure local mode + startup guards, fake Twilio REST API for
  Basic auth/form fields/chunking/continuation/error mapping, delivery ledger row, registry wiring.
- Follow-up depth tests: route script profile env passthrough + Windows uv-venv bootstrap seam;
  durable rate limit/receipts across platform recreation, stat-cache dynamic reload/last-good
  snapshot, MCP cursor preservation; persisted coalescer restore/overdue dispatch; profile-scoped
  outbound secret resolution + durable queue drain/signing loopback; dashboard enable restart seam;
  RFC 2231/encoded-word/GBK/nested multipart email parsing, reconnect seen-UID snapshot and fatal
  handler notification; SQLite ledger/queue unit tests; CLI in-process cron event execution.

## Follow-up extension: profile routing, durable admission and outbound lifecycle

- **Profile routing for bare webhook routes** (`crates/gateway/src/profile_routing.rs`,
  `crates/gateway/src/webhook.rs`): parses `gateway.profile_routes` (conjunctive matching,
  specificity ordering, bot-profile scope, numeric id coercion, profile-name validation) and
  resolves a bare route's `webhook:<route>` user id to its routed profile; explicit
  `/p/<profile>/` prefixes still win. Routes resolve scripts/skills/cron/mirror/gh tokens, rate
  limits, receipts and admission against that routed profile home. Disabled/malformed entries are
  skipped.
- **Atomic durable webhook admission** (`hermes_sqlite::SqliteWebhookLedger::claim_admission`,
  `webhook.rs`): agent-mode routes claim delivery-id + `admitting` receipt in one SQLite
  transaction before dispatch so a provider retry answers duplicate across adapter/process
  restarts; failed admissions release the delivery id and settle `admission_failed` so the retry
  processes again. `deliver_only`/`cron_job`/coalesced routes keep the in-memory replay guard.
- **Outbound durable queue failure lifecycle** (`crates/gateway/src/webhook/outbound.rs`):
  successful deliveries and terminal 3xx/4xx failures delete their durable row, while transport
  failures, 5xx and retryable 408/425/429 keep the row for the next process's restart restore
  drain (`outcome_is_terminal`).
- **Direct webhook/router dead-target short-circuiting**: the profile `DeadTargetRegistry` is now
  attached to the live router and gateway messenger in `serve`, so webhook cross-platform
  `deliver_only`/response sends and direct router replies skip targets confirmed unreachable and
  self-heal/mark whole-chat failures (`docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`, depth slice 4).

## Remaining gaps

- Webhook ingress: `/p/<profile>/` uses the routed profile home for scripts/skills/home
  channel/cron/mirror/gh tokens and bare routes now resolve `profile_routes`, but the port still
  serves one launch profile's listener without multiplexed profile adapter registries or full
  shared-bot target routing. Coalescer snapshots live in the base profile's ledger (routed profile
  is carried in the snapshot); full upstream durable session-authority admission ledger, per-run
  receipt finalization/generation recovery and paused-profile `profile_routes` refusal are not
  ported. Legacy body-only V1 signatures are intentionally rejected. Dashboard auto-restart is a
  seam with a detached default process launcher rather than the upstream restart-watcher PID/log
  lifecycle and live-session busy refusal.
- Outbound webhooks: idempotent registration bookkeeping across plugin force-reloads and
  multiplexed per-profile plugin managers remains process-local; durable queue rows re-resolve
  secrets from current profile config (a target removed before restart drops its stale rows).
- Email: no IMAP ID extension, no IPv4-only fallback/proxy support, no full reconnect watcher
  with backoff/pairing notification, no GB18030/character-set transcoding for outbound bodies
  beyond RFC 2047/2231 headers, and `message/rfc822` attached messages are treated as opaque
  attachments. STARTTLS/TLS paths are implemented via rustls but loopback tests exercise
  plaintext; `skip_attachments`/profile-less attachments are dropped rather than cached.
- SMS: text-only (no MMS media, no message status callbacks), no per-profile scoped credential
  isolation beyond the caller's resolved config, no proxy support/shared-listener multiplexing,
  no standalone outbound sender outside the gateway platform, and inbound signature validation
  requires the configured public webhook URL (insecure mode is explicit opt-in).
