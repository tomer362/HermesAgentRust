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

## Depth slice 5: Email/SMS/Telegram/Webhook bounded gaps

Bounded follow-up on `feat/platform-messaging-depth5` closing remaining adapter gaps while
preserving existing behavior and tests.

### Email (`crates/gateway/src/email.rs`)
- **IMAP ID (RFC 2971)**: after `LOGIN`, a `CAPABILITY` probe is sent and `ID (... "name"
  "hermes-agent" ...)` is issued only when the server advertises `ID`; rejected `ID` responses
  are swallowed so `SELECT` still proceeds, and servers without the capability never receive the
  command (no untagged BYE). Loopback IMAP tests cover absent/accept/reject modes and command
  ordering.
- **Outbound charset transcoding**: `outbound_charset` / `EMAIL_OUTBOUND_CHARSET` accepts
  `auto` (default; CJK bodies transcode to GB18030, ASCII/other bodies stay UTF-8), `utf-8`, and
  `gb18030`/`gbk`/`gb2312`. Bodies and RFC 2047 subject words are encoded in the selected charset
  (`Content-Type: text/plain; charset=gb18030`), with UTF-8 fallback on encoding errors.
- **`message/rfc822` attached messages**: attached messages (including `message/global`, with or
  without an attachment disposition) are decoded and rendered as a `message/rfc822` document
  attachment (`[Attached message]` + From/Subject/Date + nested text body) with a filename from
  the part or nested subject, and nested attachments are extracted recursively within the depth/
  budget bounds.
- **Attachment cache and `skip_attachments`**: profile-less adapters cache attachments into the
  active profile root (`credentials::active_root`) instead of dropping them; `skip_attachments`
  still skips all attachment/message extraction.
- **Pairing sender gate + unknown-sender pass-through**: `sender_accepted` consults the profile
  `PairingStore` (`email` approvals), and `unauthorized_dm_behavior: pair|decline`
  (`EMAIL_UNAUTHORIZED_DM_BEHAVIOR`) passes authenticated unknown senders through to the router so
  it can issue a pairing code. Unauthenticated/self/automated/local-part-only senders stay dropped.
- **Reconnect watcher**: `ReconnectWatcher` (+ `ReconnectStep`) implements exponential backoff
  (default 30 s → 300 s cap via `reconnect_initial_secs`/`reconnect_max_secs`) and one-shot
  continuous-outage attention escalation (`reconnect_attention_after_secs`, default 7200 s; emits
  `email_reconnect_needs_attention` through the fatal handler); `listen` uses the watcher after
  each failed poll and resets on success.
- **SMTP IPv4-only fallback seam**: `SmtpClient::connect_smtp_with` retries through the IPv4-only
  `LineStream::connect_ipv4` path when the primary transport attempt fails; loopback tests cover
  the fallback seam and IPv4 loopback resolution.

### SMS / Twilio (`crates/gateway/src/sms.rs`)
- **Message status callbacks**: `StatusCallback` is added to outbound `Messages.json` form posts
  when `status_callback_url`/`SMS_STATUS_CALLBACK_URL` is configured; signed inbound callback
  POSTs (`MessageStatus`/`SmsStatus` with no body) are recorded against `MessageSid`
  (`SmsStatusCallback` with status/error code/to/from/account, bounded 512 FIFO) without
  dispatching a turn, ignoring other `AccountSid`s and rejecting bad signatures.
- **Per-profile credential isolation**: `TwilioConfig::from_platform_config` resolves env fallbacks
  through the target profile's own `ProfileEnv` when `profile_root` is set, so secondary profiles
  use their own `TWILIO_*` credentials.
- **Proxy and shared-listener multiplexing**: `proxy_url`/`SMS_PROXY` builds the REST client
  through the shared proxy bootstrap; `shared_listener`/`SMS_SHARED_LISTENER` skips binding in
  `connect`, `webhook_router` exposes `/webhooks/twilio`, `/p/{profile}/webhooks/twilio` and
  `/health` for a shared ingress, and `with_listener` injects a pre-bound listener for `listen`.
- **Standalone outbound sender**: `SmsStandaloneSender` is registered as the `sms` entry's
  `standalone_sender`, resolving scoped credentials, stripping markdown, chunking at 1600 chars,
  applying the proxy and mapping Twilio errors.

### Telegram (`crates/gateway/src/telegram/{events,topics,menu}.rs`, `telegram.rs`)
- **Inbound platform-event triggers**: `normalize_platform_event` maps `message_reaction` to
  `reaction` (`emojis`, `custom_emoji_ids`, chat/message ids, bounded) and `edited_message` to
  `message_edited` (chat/message/forum-topic ids, bounded text/caption, UTC `edited_at`);
  `platform_event_source` extracts the actor/editor chat source; `with_platform_event_handler`
  receives authorized envelopes (allowlists/config/pairing, fail-closed) from polling and webhook
  dispatch. Polling `allowed_updates` includes the two update types only when a handler is set.
- **DM topic lanes**: `ensure_dm_topic` creates missing private-chat topics with
  `createForumTopic` (configured icon fields, duplicate/not-a-forum errors swallowed),
  `rename_dm_topic` calls `editForumTopic`, `setup_dm_topics` loads persisted/config lanes at
  connect, and bindings persist atomically (0600) to
  `<profile>/gateway/telegram_dm_topics.json`; `dm_topic_thread_id` resolves cached/config/
  persisted bindings.
- **Pairing-store callback authorization**: callback queries, inline queries and vault-code
  replies consult the profile `PairingStore` (injected via `with_pairing_store` or opened from
  `profile`) in addition to allowlists/config.
- **CLI command registry projection**: `set_process_command_catalog`/`process_command_catalog`
  expose a process-wide CLI command catalog; `entry()` snapshots it into each adapter and
  `merge_menu_candidates` merges it with configured `command_menu.commands` (configured entries
  win) for both the Telegram menu and inline catalog; the CLI gateway run projects
  `slash_registry::telegram_command_catalog()` before serving.

### Discord / Matrix
- Discord: `no_thread_channels`/`DISCORD_NO_THREAD_CHANNELS` and
  `free_response_auto_thread`/`DISCORD_FREE_RESPONSE_AUTO_THREAD` gate auto-threading (inline
  replies for configured no-thread and free-response channels unless opted in).
- Matrix: choice pickers now redact their seeded reaction controls on resolution and lazy expiry,
  matching model pickers.

### Webhook durability, paused routes and dashboard restart
- **Paused-profile refusal** (`profile_routing::profile_is_parked`, `webhook.rs`): deliveries
  routed to a profile home carrying `gateway.parked` (bare `profile_routes` or `/p/<profile>/`)
  answer 503 with `Retry-After: 30` before rate-limit/delivery-id recording, naming the profile for
  explicit prefixes; after unparking the same delivery id is accepted rather than answered
  duplicate.
- **Outbound hook idempotence, force reload and secret re-resolution** (`webhook/outbound.rs`,
  `webhook/outbound_runtime.rs`): `OutboundWebhookDispatcher::register` is idempotent per
  instance (pointer dedupe, count helper), `OutboundWebhookHooks::reload_profile`/`unload_profile`
  rebuild/drop only one profile's cached dispatcher across plugin force-reloads and multiplexed
  managers, restored durable queue rows re-resolve `secret_env`/target from current profile config
  at drain time (rotated secrets sign with the new secret; removed targets drop their rows), and
  `target_secret_from_profile` exposes the resolver.
- **Receipt generations and recovery** (`crates/sqlite/src/webhook_ledger.rs`, `webhook.rs`):
  admission claims bump a persisted `generation` (legacy tables migrate), `finalize_receipt` only
  settles the matching generation and refuses terminal overwrite, successful webhook `send`
  finalizes `settled`/`delivery_failed`, and adapter startup marks stale non-terminal
  `admitting`/`admitted` receipts `admission_failed` while releasing their delivery ids for retry.
- **Dashboard restart watcher seam** (`api_server/dashboard/webhooks.rs`): live-session refusal
  reads fresh `gateway_runtime.json` (alive owner pid + active turns/sessions) and reports
  `restart_busy` before spawning; `RestartCoalesce` reuses same-profile spawns within the 10 s
  cooldown and refuses another profile; the process launcher writes
  `<profile>/logs/gateway-restart.log` and `restart_log_last_line` extracts the bounded last line
  (ANSI-stripped, latest-section fallback).

### Tests
- Email: IMAP ID modes/order, GB18030 body/subject round-trip and UTF-8 fallback/auto, rfc822
  attached-message rendering + nested attachment + subject filename, profile-less active-root
  caching, pairing/unknown-sender gate, reconnect backoff/attention fake clock, IPv4 fallback.
- SMS: proxy/status/shared/profile config scoping, outbound StatusCallback + inbound signed
  callback recording/rejection/account isolation, shared-listener router, standalone sender
  loopback/scoping/missing config.
- Telegram: event normalization bounds + authorized/unauthorized dispatch + polling updates,
  pairing-store callback authorization, DM topic create/persist/reload/rename/force-create and
  error swallowing, CLI catalog merge/projection.
- Discord: no-thread/free-response auto-thread gates; Matrix: choice picker reaction redaction.
- Webhook: parked profile/bare route 503 + Retry-After + no durable record + unpark retry,
  outbound idempotent registration/reload/unload, restored queue secret rotation/target removal,
  receipt generation finalization/recovery/migration, dashboard live-busy restart refusal, restart
  coalescing/log helper.

## Remaining gaps

- Webhook ingress: `/p/<profile>/` uses the routed profile home for scripts/skills/home
  channel/cron/mirror/gh tokens and bare routes resolve `profile_routes`, but the port still
  serves one launch profile's listener without multiplexed profile adapter registries or full
  shared-bot target routing. Coalescer snapshots live in the base profile's ledger (routed profile
  is carried in the snapshot); full upstream durable session-authority admission ledger and
  cross-process run-receipt generation recovery are approximated by the local receipt generation/
  stale-recovery seam above, and paused-profile refusal checks the `gateway.parked` marker rather
  than the full multiplexed authority registry. Legacy body-only V1 signatures are intentionally
  rejected. Dashboard auto-restart is a seam with a detached default process launcher plus
  coalescing/log/live-busy refusal; it does not track child exit codes or gate on launchd drain
  budgets.
- Outbound webhooks: idempotent registration and force-reload replacement are per-profile in the
  Rust host (`reload_profile` API); there is no automatic Python plugin-manager hook, and
  multiplexed profile managers must call the reload seam after plugin/config reloads.
- Email: no IMAP/SMTP proxy support, no full cross-process reconnect watcher (in-process backoff/
  attention watcher only; reconnects rely on the host adapter recreate path), and TLS/STARTTLS
  endpoints and IPv4 fallback are covered by seams/loopback rather than live TLS servers.
  `message/rfc822` is rendered as a text document attachment (no nested message threading).
- SMS: text-only (no MMS media), no signature-independent status callback replay protection
  beyond SID upsert, and no outbound message-status polling; proxy is wired into the REST client
  but not the inbound listener.
- Telegram: rich-message (`sendRichMessage`) formatting remains unported; DM topic seed messages
  (now posted as `📌 <topic>` after `createForumTopic`) were ported in depth slice 7, along with
  live Telegram gate refresh, the model-picker expensive-model warning confirmation and live
  slash-confirm callback binding; pairing-store authorization is wired for callbacks/inline/vault
  replies, not for all media downloads. CLI command projection includes the full CLI registry
  (no gateway-only/plugin/skill dynamic catalog gating).
