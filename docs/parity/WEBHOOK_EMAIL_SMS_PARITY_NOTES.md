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
- Dynamic subscriptions reload from `<profile>/webhook_subscriptions.json` on request with static
  routes taking precedence and invalid/blank-secret/disabled-scope entries skipped. MCP event
  control envelopes are answered without an agent run: `verification` challenge echo,
  `terminated` removes the dynamic route and MCP cursor state, `gap` stores the fresh cursor, unknown
  `type` envelopes are acknowledged/ignored, occurrences dedupe on `eventId` (`mcp-event:<id>`),
  and `{data}` prompt rendering uses the whole payload with the 32k truncation note.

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

### Email (`crates/gateway/src/email.rs`)
- Config parsing from `platforms.email` extra and `EMAIL_*` env fallbacks (address, password,
  IMAP/SMTP hosts/ports, implicit TLS / STARTTLS / plain, TLS verification, poll interval,
  skip attachments, sender-authentication requirement, `authserv_id`, max message length, profile
  root). Unknown security modes fall back to secure defaults.
- IMAP client: implicit TLS via rustls, STARTTLS upgrade, login, SELECT INBOX, UID SEARCH
  UNSEEN/ALL, bounded header preflight fetch (`BODY.PEEK[HEADER.FIELDS ...]`) before full RFC822
  fetch, UID STORE `\Seen`, graceful logout; first-connect baseline marks existing mail seen,
  seen-UID set bounded and retained across reconnect probes.
- MIME/message parsing: RFC 2047 header decoding, robust single-addr-spec `From:` extraction
  (ASCII-only case folding, multi-address/group/unterminated-quote rejection), automated sender
  detection, plain-text preferred body with HTML fallback stripping, base64/quoted-printable
  transfer decoding, multipart attachments cached into the profile media cache (image/doc
  classification), subject prefix for new threads and reply-thread context.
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
  `email_smtp_connect_error`).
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
  signature families; filter/prompt helpers; outbound config parsing, signed payload shape,
  4xx/5xx/3xx retry behavior, safe mode, queue flush.
- Email: config/env parsing, address/header/body/automation helpers, DMARC/SPF/DKIM/alignment and
  topmost/authserv pinning, allowlist/self/automated/authentication gate, loopback fake IMAP +
  SMTP servers for inbound poll/dispatch/media caching, outbound threading/chunking/attachment
  policy rejection, SMTP auth failure + missing config fatal errors, polling listener shutdown,
  delivery ledger row, registry/settings parsing.
- SMS: config parsing, markdown stripping, Twilio signature + port variant, loopback webhook
  signature/dedupe/echo/size cap, insecure local mode + startup guards, fake Twilio REST API for
  Basic auth/form fields/chunking/continuation/error mapping, delivery ledger row, registry wiring.

## Remaining gaps

- Webhook ingress: route `script` filter/transform execution is not ported — a route configuring
  a script currently vetoes with `ignored reason=script` (fail-closed) instead of running it;
  `cron_job` triggers answer 501; `github_comment` delivery, `mirror_to_session`, and multiplex
  `/p/<profile>/` serving with profile registries are not implemented. Route `skills` prompt
  injection and profile `home_channel` fallback for delivery are now supported (see
  `PLATFORM_MESSAGING_PARITY_NOTES.md`, adapter depth section).
  Idempotency/rate limits/coalescer state are in-memory (no durable admission ledger, run
  receipts, finalization recovery, or cross-restart replay protection). Dynamic subscription
  reloading reads the file per request instead of stat caching; MCP event route creation/grant
  storage is not ported. Legacy body-only V1 signatures are intentionally rejected.
- Outbound webhooks: parsing/dispatch is wired to `hermes hooks test` and exposed as a gateway
  library API, but agent-runtime lifecycle event emission points (`post_tool_call`,
  `on_session_end`, etc.) are not yet connected in the Rust runtime/CLI agent loop.
  Profile-scoped multiplex secret resolution uses the caller's env closure; queue drain at
  process exit and idempotent registration bookkeeping are not persisted.
- Email: uses simple MIME parsing (no full RFC 2231/encoded-word folding, GBK family charset
  caveats), no IMAP ID extension, no IPv4-only fallback/proxy support, no reconnect watcher/
  fatal-error notification or pairing integration, and attachments are only extracted from
  top-level multipart bodies. STARTTLS/TLS paths are implemented via rustls but loopback tests
  exercise plaintext; `skip_attachments`/profile-less attachments are dropped rather than cached.
- SMS: text-only (no MMS media, no message status callbacks), no per-profile scoped credential
  isolation beyond the caller's resolved config, no proxy support/shared-listener multiplexing,
  no standalone outbound sender outside the gateway platform, and inbound signature validation
  requires the configured public webhook URL (insecure mode is explicit opt-in).
