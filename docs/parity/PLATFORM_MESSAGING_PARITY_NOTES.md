# Messaging platform expansion — parity notes

This branch extends Telegram and adds two text-first adapters (WhatsApp Cloud and Matrix) to the
Rust gateway while preserving the existing Discord/Slack/Telegram text behavior and tests.

## Implemented

### Telegram (`crates/gateway/src/telegram.rs`, `telegram/interactions.rs`)
- Inbound media normalization for photos (largest size), documents, video/video notes/animation,
  audio, voice and stickers; media-only messages and captions; replies to captioned media.
- Inbound media download through `getFile` + the file endpoint (configurable `base_file_url`),
  bounded by `max_attachment_bytes`, SSRF-checked through the shared media layer, and cached into
  `<profile>/cache/{images,audio,videos,documents}` with attachment notices on failure.
- Outbound media via `sendPhoto`/`sendVideo`/`sendAudio`/`sendVoice`/`sendSticker`/`sendDocument`
  multipart uploads, caption/reply/topic fields, local-path validation against `MediaPolicy`
  (credential/system denylist, strict recency, allowlist) and SSRF-checked remote URL fetches.
- Edits via `editMessageText` (overflow split with continuation sends), `deleteMessage`,
  `sendMessageDraft` streaming drafts, `setMessageReaction` add/clear, and processing lifecycle
  reactions (👀 → 👍/👎, configurable via `reactions`/`TELEGRAM_REACTIONS`).
- Inline-keyboard approval, slash-confirm and clarify prompts with `answerCallbackQuery`,
  authorized callback-query handling (`ea:/sc:/cl:` callback data), duplicate/stale-tap handling,
  card finalization (buttons removed) and recorded interaction decisions.
- Forum chat type fixes (General topic thread `1`), reply-to-bot gating, entity-aware mention
  detection (`mention`, `text_mention`, `bot_command` `/cmd@bot`, narrow fallback), mention text
  cleaning, `require_mention`, free-response chats/topics, allowed chats/topics, ignored threads,
  mention patterns, and `bots_require_mention`.
- Profile media policy/cache wiring via `profile_root` injected by `serve` for built-in adapters.

### WhatsApp Cloud (`crates/gateway/src/whatsapp_cloud.rs`)
- Config parsing from `platforms.whatsapp_cloud` with `WHATSAPP_CLOUD_*` env fallbacks
  (phone number id, access token, app secret, verify token, WABA id, API version, base URL,
  webhook host/port/path, max attachment bytes).
- Authenticated inbound webhook server: GET `hub.mode`/`hub.verify_token`/`hub.challenge`
  handshake (constant-time token compare, refuses without verify token), POST
  `X-Hub-Signature-256` HMAC-SHA256 over the raw body (constant-time, refuses without app secret),
  body size cap, health endpoint, WABA/phone-number identity filtering, FIFO wamid dedup and
  reply-to-own-message text resolution.
- Inbound normalization for text, image/video/audio/voice/document/sticker captions, button and
  interactive (`button_reply`/`list_reply`) replies, locations/contacts, reply context and
  timestamps; group-shaped/contentless payloads dropped.
- Two-step Graph media download (`/<version>/<media_id>` → signed URL with bearer auth),
  SSRF-checked and cached under `cache/<kind>`.
- Outbound Graph sending with bearer auth, 4096-character chunking, reply context, 2-step media
  upload (size caps per type), local-path `MediaPolicy` validation, public-link sends with URL
  safety validation, reactions (add/remove), read/typing indicator, error mapping
  (429/5xx/401/403/404/Graph codes) and retry hints.
- Authz names `WHATSAPP_CLOUD_ALLOWED_USERS` / `WHATSAPP_CLOUD_ALLOW_ALL_USERS` with
  allowlist-suppresses-pairing.

### Matrix (`crates/gateway/src/matrix.rs`)
- Config parsing from `platforms.matrix` with `MATRIX_*` env fallbacks (homeserver, access token,
  user id, password, device id, max message/media bytes, mention policy, free/allowed rooms,
  thread/session scope, reactions, sync timeout).
- Access-token (`whoami`) or password (`login`) authentication with token redaction in errors.
- `/sync` long polling with since tokens, event dedup, invite/group/DM detection via member state
  and `m.direct` account data, allowed-room filtering, mention gating (`require_mention` default
  true, `free_response_rooms`, `thread_require_mention`), mention stripping, reply fallback text
  extraction, real and synthetic thread roots, `!command` → `/command`, and media normalization
  (`m.image`/`m.file`/`m.audio`/`m.video`, MSC3245 voice).
- Outbound chunking by UTF-8 bytes (`LengthUnit::Bytes`), reply/thread relation metadata,
  `m.replace` edits, `m.annotation` reactions with tracked redaction for removal, redaction delete,
  typing, authenticated media upload/download with policy/cache integration and lifecycle
  reactions (👀 + ✅/❌).
- Authz names `MATRIX_ALLOWED_USERS` / `MATRIX_ALLOW_ALL_USERS`.

### Gateway/CLI wiring
- Built-in registry includes `whatsapp_cloud` and `matrix`; `serve` selects `access_token`-style
  config blocks, injects `profile_root` for media policy/cache, and uses platform authz.
- `platforms.telegram` / `platforms.whatsapp_cloud` / `platforms.matrix` (and `gateway.*`
  shorthands) parse through `GatewaySettings`; CLI status/dump env lists, cron delivery target
  recognition and webhook target list include the new platforms.
- Delivery ledger target parsing preserves colon-containing Matrix room IDs and `$event` threads
  (`matrix:!room:server:$event`); WhatsApp Cloud targets parse as `whatsapp_cloud:<wa_id>`.

### Tests
- Loopback/fake API servers for Telegram Bot API (+ file endpoint), WhatsApp Graph API and Matrix
  Client-Server API.
- Coverage for authz denials, inbound normalization, media download/cache and outbound policy
  denials/uploads, edits/drafts/reactions/typing, approval/clarify interactions and callback
  authorization/duplicates/stale errors, mention/topic gating, config/registry parsing, delivery
  ledger integration and error-kind mapping.

## Remaining gaps

- Telegram: MarkdownV2/rich-message rendering (replies remain plain text), albums/media groups,
  webhook receive mode, proxies/fallback IPs, polling stall watchdog, DM topic lanes, inbound
  edit/reaction event triggers, document-text inlining, and full live binding of slash-confirm
  callback decisions to gateway waiters (approval card taps, approval text replies and clarify
  taps resolve their live gateway queues; slash-confirm decisions remain recorded locally like
  Discord/Slack). Callback authorization does not consult the pairing store (only
  allowlists/config/env).
- WhatsApp Cloud: group chats (Meta DM-shaped payloads only), templates, document-text inlining,
  voice-note transcoding, full approval/clarify prompt state for interactive button taps (inbound
  taps normalize to their title), retry-after business-use-case header parsing, and shared
  ingress/multiplex profile prefixes.
- Matrix: end-to-end encryption (Olm/Megolm), encrypted media decryption, invite auto-join,
  cross-signing/key verification, approval/model/choice reaction prompts, catch-up replay windows,
  proxies, rich HTML/markdown rendering, room display-name resolution, and preserving named-group
  DM conflict rules.
- Shared media: remote sandbox fetches remain unported; DNS-pinning against rebinding at connect
  time, magic-byte validation/transcoding, Docker path translation and connector download roots
  are implemented in `docs/parity/PLATFORM_EXTENSIONS_GAPS.md` (platform/media follow-up slice).
- Slash-confirm decisions are still recorded/finalized locally; clarify button taps resolve the
  live gateway clarify queue and approval cards/text replies resolve the shared gateway approval
  registry (see the gateway clarify slice below and `docs/parity/GATEWAY_APPROVAL_PARITY.md`).
  Wiring slash-confirm decisions into live gateway waiters remains a follow-up.

---

# Signal / Mattermost / Microsoft Teams extension

This branch adds bounded adapters for Signal (`crates/gateway/src/signal.rs`), Mattermost
(`crates/gateway/src/mattermost.rs`) and Microsoft Teams (`crates/gateway/src/teams.rs`), wired
through `PlatformRegistry::with_builtin`, `GatewaySettings` shorthand blocks, `serve` credential
detection, delivery target parsing and CLI status/dump/cron platform recognition.

## Signal

### Implemented
- Config parsing from `platforms.signal` with `SIGNAL_*` env fallbacks (`http_url`, `account`,
  `ignore_stories`, `require_mention`, `group_allowed_users`, `max_attachment_bytes`,
  `poll_interval_ms`, `reactions`, `max_message_length`).
- signal-cli HTTP daemon health check (`GET /api/v1/check`) and JSON-RPC 2.0 client
  (`POST /api/v1/rpc`): `receive` polling loop with cancellation, bounded backoff and
  rate-limit retry-after hints; `send`, `getAttachment`, `listContacts`, `getContact`,
  `sendTyping` and `sendReaction` calls.
- Inbound envelope normalization: Note-to-Self / sync-sent promotion with outbound-echo
  suppression, self-message filtering, story filtering, `editMessage.dataMessage` unwrapping,
  DM vs `group:<id>` chats, group allowlist (`*` or explicit IDs, unset disables groups),
  `require_mention` + mention stripping, `\uFFFC` mention rendering, quote/reply metadata,
  sender UUID ↔ phone tracking, and timestamp-based message IDs.
- Inbound attachments fetched through `getAttachment` (base64), size-capped, MIME/extension
  chosen, and cached under `<profile>/cache/{images,audio,videos,documents}` only when the
  sender passes the shared authz allowlists.
- Outbound Markdown → Signal plain text + UTF-16 `textStyle`/`textStyles` body ranges
  (bold/italic/strike/monospace/code blocks/headings/bullets), UTF-16 chunking at 8000 units
  with per-chunk translated ranges, quote parameters (`quoteTimestamp`/`quoteAuthor`/
  `quoteMessage`), recipient UUID upgrade via `listContacts`, validation of `results` delivery
  status, error-kind/retry-after mapping, local media `MediaPolicy` validation, SSRF-checked
  remote URL staging, reactions (add/remove) and processing lifecycle (👀 → ✅/❌).
- Authz env names `SIGNAL_ALLOWED_USERS` / `SIGNAL_ALLOW_ALL_USERS` with
  allowlist-suppresses-pairing; group allowlist from `SIGNAL_GROUP_ALLOWED_USERS`.

### Remaining gaps
- Upstream SSE listener (`/api/v1/events`) is replaced by JSON-RPC `receive` polling; daemon
  health monitor/forced reconnect and SSE reconnect jitter are not ported.
- No attachment rate-limit token-bucket scheduler/pacing notices or multi-image batching
  (single attachment per `send`; `send_media` is one file). AAC→M4A ffmpeg remux, magic-byte
  extension sniffing, and inbound attachment error notices are not ported.
- Attachment download authorization consults env/config allowlists only (not the pairing store);
  `display_typing` stop RPC and typing failure backoff are simplified.
- No MessageEdit support (Signal has no edit API; capability advertises `supports_edit: false`),
  no document-text inlining, and Signal profile/group display-name caching is minimal.

## Mattermost

### Implemented
- Config parsing from `platforms.mattermost` with `MATTERMOST_*` env fallbacks (`url`, `token`,
  `reply_mode` thread/off, `require_mention` default true, `free_response_channels`,
  `allowed_channels`, `max_media_bytes`, `max_message_length`).
- REST v4 client with bearer auth, path-traversal rejection, status/error mapping and
  Retry-After parsing; `connect` authenticates via `GET /users/me` and records bot ID/username.
- WebSocket listener (`/api/v4/websocket`) with `authentication_challenge`, text/binary event
  parsing, ping/pong, cancellation and bounded reconnect backoff.
- Inbound `posted` event normalization (double-encoded post JSON or object): own/system post
  filtering, LRU post-id dedupe, DM/group/channel mapping, channel allowlist, mention gating and
  stripping, free-response channels, leading-space slash commands, `reply_mode=thread` root
  resolution (reply `root_id` or top-level post id), thread metadata, `from_bot`/configured bot
  classification, and authenticated file info + download caching under the profile media cache
  for authorized senders only.
- Outbound posts with 4000-char Markdown chunking, image-markdown `![alt](url)` → URL
  formatting, `props.disable_mentions`, thread root resolution (`GET /posts/{id}` including
  reply→root and top-level roots), broken-thread-root flat fallback with warning for
  `metadata.notify`, edits (`PUT /posts/{id}/patch`), deletes, reactions add/remove, typing,
  file uploads (multipart `/files` + `file_ids` post), remote URL SSRF-checked upload with text
  fallback, local path `MediaPolicy` checks, chat info lookup and error kinds.
- Authz env names `MATTERMOST_ALLOWED_USERS` / `MATTERMOST_ALLOW_ALL_USERS` /
  `MATTERMOST_ALLOW_BOTS` with allowlist-suppresses-pairing.

### Remaining gaps
- Polling receive mode is not implemented (WebSocket only). WebSocket heartbeat/reconnect
  jitter and permanent auth failure surfacing are simplified (bounded retry loop).
- Multi-image batch posting with 5-file chunking, batch pacing notices, and progressive
  status/thread progress bubbles from upstream are not ported.
- Attachment fetch authorization consults env/config allowlists only (not pairing); filename
  MIME detection is conservative; no media magic-byte validation/transcoding.
- Message progress/interim assistant streaming, channel prompt resolution, interactive setup,
  standalone cron sender, proxy controls, and team/channel directory resolution are not ported.

## Microsoft Teams

### Implemented
- Config parsing from `platforms.teams` with `TEAMS_*` env fallbacks (`client_id`,
  `client_secret`, `tenant_id`, `port` default 3978, `host`, `service_url`, `token_url`,
  `jwks_url`, `require_mention` default false, `max_media_bytes`, `max_message_length`,
  `allow_private_urls` explicit opt-in for loopback/private test and self-hosted proxies).
- Strict Bot Framework URL validation: `service_url` official host allowlist (HTTPS/443)
  unless `allow_private_urls`; token/JWKS URL allowlists; conversation-id and activity-id
  charset checks; explicit service/token/JWKS URL overrides only with private opt-in.
- Inbound authenticated webhook server on `/api/messages` (body cap 1 MiB, `/health`), bearer
  JWT verification through an injectable `TeamsTokenVerifier` or the default RS256 verifier
  (Bot Framework JWKS fetch/cache, kid/alg/exp/nbf/iss/aud checks using `ring`); missing/bad
  tokens return 401, malformed JSON 400, oversized 413.
- Activity normalization: message activities only, self/bot-loop filtering via app ID/`28:`
  recipient spellings, LRU id dedupe, personal/groupChat/channel conversation mapping, tenant
  scope, reply/thread `replyToId` handling, `require_mention` gating by mention entity `<at>`
  tag or reply-to-bot tracking, `<at>` stripping, per-conversation `serviceUrl` capture, and
  attachment caching (file download info, authenticated Bot Framework connector downloads,
  images/other URLs) with SSRF/media-size checks, preference ordering
  document > image > video > audio and authorized-sender-only downloads.
- Outbound Bot Framework client-credentials token acquisition with cached expiry and secret
  redaction, 28 000-char Markdown chunking, message activities with markdown format, reply
  activity POST with flat fallback, edits (PUT), deletes (DELETE), typing activities, local
  media `MediaPolicy` checks + base64 data-URI attachments, remote URL SSRF validation by
  reference, conversation chat info and error-kind/Retry-After mapping.
- Authz env names `TEAMS_ALLOWED_USERS` / `TEAMS_ALLOW_ALL_USERS`.

### Remaining gaps
- Adaptive Card approval/clarify invoke actions are acknowledged with a generic unsupported
  message (decision recording/finalization, card previews and approval requester binding are
  not ported).
- The live default RS256/JWKS verifier is implemented but not exercised against live Microsoft
  endpoints in tests; tests use the injectable verifier (JWT signature/JWKS fetch behavior is
  covered only structurally).
- No meeting-summary incoming-webhook/Graph delivery writer, no typing indicator clearing,
  no streaming/draft updates, no file-consent/SharePoint upload flow, and no proactive
  conversation-reference storage beyond captured `serviceUrl`.
- Attachment fetch authorization consults env/config allowlists only (not pairing); media
  downloads do not perform magic-byte validation/transcoding; cover-image/card attachments
  beyond the supported download-info/image/URL forms are skipped.
- `allow_private_urls` is an explicit non-upstream escape hatch used for loopback fake-server
  tests; production configs should leave it off.

## Shared wiring and tests
- Registry includes `signal`, `mattermost`, `teams`; `GatewaySettings` shorthand accepts
  `gateway.signal` / `gateway.mattermost` / `gateway.teams`; `serve::platform_enabled`
  recognizes config-only credential blocks (`http_url`+`account`, `url`+`token`,
  `client_id`+`client_secret`+`tenant_id`).
- Delivery targets preserve colon-containing Signal group IDs
  (`signal:group:<id>`) and Teams conversation IDs (`teams:19:...@thread.tacv2`); Mattermost
  targets remain `mattermost:<channel>[:<root>]`; CLI `dump`/`status` platform env detection
  and cron delivery platform recognition include all three.
- Loopback/fake HTTP/WebSocket servers test inbound normalization, signature/JWT/authz denial,
  media policy and SSRF rejection, chunking, threads/quotes/edits/reactions/typing, polling
  dedupe, error mapping, registry/settings/delivery wiring and ledger delivery.


---

# IRC / Google Chat / ntfy extension

This branch adds bounded adapters for IRC (`crates/gateway/src/irc.rs`), Google Chat
(`crates/gateway/src/google_chat.rs`) and ntfy (`crates/gateway/src/ntfy.rs`), wired through
`PlatformRegistry::with_builtin`, `GatewaySettings` shorthand blocks, `serve` config-only
enablement, delivery target parsing/ledger targets, CLI `dump`/`status` env recognition, cron
home-channel/target recognition, webhook delivery-target lists and the config env catalog
(`crates/config/src/defaults.json`).

## IRC

### Implemented
- Config parsing from `platforms.irc` with `IRC_*` env precedence matching upstream
  `_env_or_extra` (`server`, `port` default 6697, `nickname` default `hermes-bot`,
  `channel` including comma-separated joins, `use_tls` default true, `server_password`,
  `nickserv_password`, legacy `allowed_users`, `max_message_length` default 450,
  `connect_timeout_ms`).
- Plain TCP and TLS (`tokio-rustls` + `webpki-roots`) transport; `PASS`/`NICK`/`USER`
  registration, bounded nick-collision retries (`432`/`433`), `464`/`465` rejection,
  registration timeout, `PING`/`PONG`, optional NickServ IDENTIFY, channel JOINs, `QUIT` on
  disconnect, and recorded fatal error codes.
- Inbound `PRIVMSG` normalization: self-filter, CTCP ACTION (`/me`) conversion, other CTCP
  suppression, channel (`#`/`&`) vs DM routing (DM chat id is the sender nick), case-insensitive
  channel nickname addressing (`nick:`, `nick,`, `nick `), optional legacy nick allowlist, and
  unique per-line message IDs/timestamps.
- Outbound markdown stripping (bold/italic/code/fences/images/links), CR/LF/NUL protocol
  injection neutralization, UTF-8-byte-aware chunking against the 512-byte IRC line limit and
  configured max length, invalid-target rejection, and error results.
- Authz env names `IRC_ALLOWED_USERS` / `IRC_ALLOW_ALL_USERS`; `Entry` required env
  `IRC_SERVER` + `IRC_CHANNEL`.

### Remaining gaps
- No automatic reconnect loop after a dropped connection (connection-lost fatal state is
  recorded); TLS handshake is implemented but not exercised against a live TLS server in tests.
- NickServ identification is sent immediately without upstream's 2s settle delay; multi-channel
  joins are sent as separate `JOIN` lines rather than one comma list; flood-protection pacing is
  not enforced.
- No standalone out-of-process IRC sender; cron delivery uses the live gateway messenger and
  ledger path. Nicknames remain case-sensitive in router env allowlists (adapter legacy
  `allowed_users` matching is case-insensitive).
- Upstream scoped credential identity lock across profiles is not ported.

## Google Chat

### Implemented
- Config parsing from `platforms.google_chat` with `GOOGLE_CHAT_*` / `GOOGLE_CLOUD_PROJECT` /
  `GOOGLE_APPLICATION_CREDENTIALS` fallbacks (`project_id`, `subscription_name`, HTTP events
  URL/audience/service-account email, service-account JSON path or inline, API base URL, JWKS
  URL, webhook host/port/path, max message/attachment bytes, retry delay/counts,
  `allow_private_urls` loopback test opt-in). Validation enforces the subscription path pattern
  and project match, requires HTTP callback URL or project+subscription, and validates URLs.
- Authenticated HTTP callback server (default `/api/platforms/google_chat/events`, `/health`,
  1 MiB body cap): Google-signed OIDC RS256 JWTs verified against Google JWKS with kid/alg/exp/
  nbf/issuer/audience checks (ring) or an injected `GoogleChatTokenVerifier`; expected
  service-account email claim enforced fail-closed (401/403), malformed JSON 400, oversized 413.
- Envelope parsing for Workspace Add-ons, native Chat API and relay-flat formats; membership
  events cache the bot user id; card/widget events are acknowledged without dispatch; bot
  sender/self filtering, message-name LRU dedup, DM main-flow vs side-thread tracking, group
  threads, slash command `/cmd_<id>` normalization, timestamps and email-as-user-id identity.
- Inbound attachments (authorized senders only) via `media.download` resource names or
  Google-owned-HTTPS `downloadUri` with SSRF/size checks and caching under the profile media
  cache; legacy thread-count/bot-id caches are in-memory only.
- Outbound Chat REST API with service-account JWT bearer minting (`ring` RS256 assertion +
  OAuth token exchange, cached token) or an injected token provider; Markdown-to-Chat dialect
  formatting (`format_message`), 4000-character chunking, thread metadata with
  `messageReplyOption=REPLY_MESSAGE_FALLBACK_TO_NEW_THREAD`, bounded 429/5xx retry, error-kind
  and Retry-After mapping, edits (`PATCH updateMask=text`, truncation), deletes, chat info,
  Cards v2 spec rendering (`card_spec_to_cards_v2`) + `send_card`, and media fallback (remote
  URL posted as text; local files post `/setup-files` OAuth notice and fail closed).
- Authz env names `GOOGLE_CHAT_ALLOWED_USERS` / `GOOGLE_CHAT_ALLOW_ALL_USERS`; `Entry` required
  env `GOOGLE_CHAT_SERVICE_ACCOUNT_JSON`.

### Remaining gaps
- Cloud Pub/Sub pull inbound is not implemented (config validates it, but `connect` records
  `pubsub_pull_not_supported` and refuses to start without `http_events_url`).
- Native file attachments via per-user OAuth `media.upload` and `/setup-files` token store are
  not ported; remote `downloadUri` and resource-name downloads are supported for inbound.
- Interactive Card v2 clicks/clarify/approval actions are acknowledged only; visible typing
  markers/typing-card patch-in-place, ADC fallback, proxy error redaction helpers, persisted
  thread-count/bot-id caches, and streaming draft edits are not ported.
- `allow_private_urls` is a non-upstream loopback test escape hatch for API/JWKS/token/attachment
  endpoints; production configs should leave it off.

## ntfy

### Implemented
- Config parsing from `platforms.ntfy` with `NTFY_*` env fallbacks (`server` default
  `https://ntfy.sh`, `topic`, `publish_topic` default topic, `token`, `markdown`,
  `max_message_length` default 4096, stream read timeout).
- Auth header builder (`user:pass` → Basic, otherwise Bearer, whitespace-stripped) and publish
  headers (`Content-Type: text/plain; charset=utf-8`, `X-Tags: hermes-agent`, optional
  `X-Markdown: true`).
- Streaming subscribe listener (`GET <server>/<topic>/json?poll=false`, NDJSON keepalive/message
  events) with authenticated headers, bounded reconnect backoff, read timeout, fatal
  `ntfy_unauthorized` (401) / `ntfy_topic_not_found` (404) states, dedup by message id
  (bounded FIFO), echo-tag suppression, empty-body skip, and topic-as-identity normalization
  (`user_id == topic`; publisher `title` ignored).
- Outbound publish POST with topic mapping (`metadata.publish_topic` → configured publish topic →
  subscribe topic → chat id), 4096-character chunking with continuation message ids, response id
  fallback, transport timeout handling, token redaction in errors, and HTTP error-kind/
  Retry-After mapping. (Upstream truncates over-limit bodies; this port chunks them to avoid
  data loss and still advertises the 4096 capability limit.)
- Authz env names `NTFY_ALLOWED_USERS` / `NTFY_ALLOW_ALL_USERS`; `Entry` required env
  `NTFY_TOPIC`.

### Remaining gaps
- No separate SSE endpoint or attachment/thread support (ntfy has no thread/attachment
  primitive); reconnect backoff timings are fixed to upstream seconds and not injectable.
- Standalone out-of-process sender is not ported; cron delivery uses the live gateway messenger
  and ledger path.
- Message dedup is bounded FIFO without TTL expiry; proxy error-description helpers are not
  ported.

## Shared wiring and tests
- `PlatformRegistry::with_builtin` registers `irc`, `google_chat` and `ntfy`; `GatewaySettings`
  shorthand accepts `gateway.irc` / `gateway.google_chat` / `gateway.ntfy`; `serve::platform_enabled`
  recognizes config-only `server`+`channel`, `topic`, and Google Chat HTTP/Pub/Sub+credential
  blocks; delivery targets parse `irc:<channel>`, `google_chat:<space>[:<thread>]`,
  `ntfy:<topic>` plus home targets; cron recognizes bare platform names and IRC_CHANNEL /
  NTFY_TOPIC fallbacks; CLI status/dump env detection, webhook target lists and config env
  catalog include all three.
- Loopback/fake TCP and HTTP(S) servers cover IRC registration/join/PONG/inbound gating/actions
  and outbound byte chunking, ntfy authenticated streaming/dedup/echo/fatal statuses/topic
  mapping/chunking/errors, and Google Chat JWT/JWKS verification denial, envelope/thread/mention/
  dedup normalization, authorized attachment download/cache, service-account JWT assertion
  exchange, outbound chunking/threads/retry/cards/edit/delete/media fallback/errors, plus
  registry/settings/delivery/CLI wiring.

---

# Discord / Slack platform extension depth slice

Bounded depth extension for the Discord and Slack adapters on branch
`feat/platform-extensions-depth`: Discord missed-message recovery with the profile SQLite ledger
(`<profile>/gateway/discord_message_recovery.db`), live history backfill, forum channel posting,
gateway liveness watchdog, bot-tag debounce continuations and username-to-ID allowlist
resolution; Slack model-picker/vault-code Block Kit actions, thread history
hydration/rehydration with persisted watermarks and thread-root image recovery, bounded
multi-workspace token loading/routing and the cross-process app-token lock; shared media
magic-byte validation, bounded BMP/ICO -> PNG transcoding, audio container extension sniffing
and connector download roots. Details, tests and remaining gaps are tracked in
`docs/parity/PLATFORM_EXTENSIONS_GAPS.md`.

---

# Gateway clarify transport and live messaging bridge slice

This bounded extension wires the gateway-side clarify queue and the live platform messaging tools
without changing the CLI/TUI/RPC clarify contracts.

## Implemented
- `crates/gateway/src/clarify.rs` — in-memory pending clarify registry keyed by clarify id and
  session key (FIFO per session, first-writer-wins resolution, `get_pending`,
  `get_pending_for_session(include_choice_prompts)`, `mark_awaiting_text`, `clear_session`,
  `clear_all`). Waits are async, bounded by `agent.clarify_timeout` / legacy `clarify.timeout`
  (default 90s, `<= 0` unlimited), cancellation-token aware, and a dropped waiter withdraws its
  entry fail-closed.
- Authority checks modelled on `gateway/approval_actor.py`: requester, `approvals.approvers`
  (`["*"]` default), explicit approvers and admin ids; refusal carries the requester name used by
  UI surfaces.
- Text-intercept parser matching upstream `approval/clarify_gateway.py`: case-insensitive labels
  ignoring `(Recommended)`, 1-based numeric picks, `skip`/SKIPPED, open-ended/Other free text,
  comma/space multi-select returning a JSON array, invalid selection retention (armed for retry)
  versus free-prose rejection (withdraws the prompt and routes the message), plus CANCELLED.
- Adapter delivery seam on `Platform` (`renders_clarify_buttons`, `send_clarify` numbered-text
  default, `retire_clarify_card`, `attach_clarify_registry`). Telegram, Discord and Slack override
  the seam with their button cards and resolve live pending entries (and authority-check the
  clicker) from their callback handlers; other adapters use the text fallback. Multi-select
  questions use the numbered text fallback on every adapter so comma/space replies work
  cross-platform.
- Router integration: pending clarify prompts own the turn; typed replies intercept before busy
  admission (`resolved` consumed, invalid selection retained, prose withdrawn and rerouted), `/stop`
  and `/new`/`/reset` cancel pending prompts, `/steer` withdraws the prompt before queuing guidance,
  shutdown clears all pending entries, and every messaging turn builds a `MessagingClarifyPrompt`
  with source authority and profile timeout.
- Media/gateway turn wiring: `AgentTurnRunner` exposes the `clarify` tool with the messaging prompt
  surface and attaches `GatewayMessenger`/`MessagingContext` (profile-layered `.env` allowlist plus
  current platform/chat/thread/message id) before tool definitions are built, so `message_agent`
  and `react_to_message` are reachable in default messaging turns; both still fail closed without
  an allowlist/current message. API-only turns keep the explicit toolset opt-in.
- API server streamed clarify: streaming turns emit `clarify.request` events and expose the
  `clarify` tool when `platform_toolsets` explicitly opts in (so existing API tool lists stay
  unchanged); `POST /v1/runs/{run_id}/clarify` resolves a pending streamed prompt (empty answer =
  skip) and keeps `409 not_found` when none is pending. WS/TUI continue through the existing RPC
  `clarify` server-request and `clarify.lock` paths.

## Tests
- Deterministic fake-clock/fake-registry/fake-platform/fake-authority tests in
  `crates/gateway/src/clarify.rs` (lifecycle, first-writer-wins, clear preserving answers,
  timeout with paused tokio clock, cancellation, text parser, authority, prompt delivery/fallback/
  refusal, multi-select).
- Router tests for text-intercept while busy, invalid selection/retry/skip, prose withdrawal and
  reroute, `/stop`, `/new`, `/steer` release, and turn prompt wiring.
- Adapter callback tests resolving live registries and refusing unauthorized clicks for Telegram,
  Discord and Slack.
- API clarify route/Sse prompt tests and gateway tool-surface tests for clarify/messaging opt-in.

## Remaining gaps
- Pending clarify entries are process-local (no cross-process migration/replay); durable session
  authority generations and ownership epochs are still not ported.
- Slash-confirm button/reaction callbacks remain local decisions; clarification taps/text replies
  and approval cards/typed replies are bound to live waiters
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`).
- API streamed clarify requires explicit `platform_toolsets.<platform>: [clarify]` opt-in and has
  no `execution_generation` epoch check; `/v1/runs/{id}/resolve-unknown` remains the authorityless
  `409 not_found` refusal. `/v1/responses` streams events but has no clarify answer route.
- Native multi-select toggle buttons (Telegram `t0`/`go` style), card retirement network edits and
  `approval_actor` slash-policy admin rules are not ported; multi-select uses the text fallback.
- `message_agent` now supports Bot Mode roster/peer/relay/local routing, fan-out, cancel and
  delivery status/poll for managed Bot Chat sessions (see
  `docs/parity/BOT_MODE_PEER_MESSAGING_PARITY.md`); background reply wake into a sender's Bot Chat
  and a live local profile authority remain unported. `react_to_message` also writes durable
  message-store reactions and emits `message.reaction` events; the platform bridge path remains.


---

# Gateway approval transport and live waiter binding slice

Approval authority, shared pending registry, live messaging cards and `/approve`/`/deny` reply
resolution are documented in `docs/parity/GATEWAY_APPROVAL_PARITY.md`.

---

# Platform adapter depth extension (bounded)

This slice picks concrete remaining gaps across Telegram, Discord, Slack, WhatsApp Cloud, Signal,
Matrix, Mattermost, Teams, webhook delivery and shared proxy handling while preserving existing
adapters, fail-closed authorization, approval/clarify gating and tests.

## Implemented

### Shared proxy bootstrap (`crates/gateway/src/proxy.rs`)
- Per-platform resolution (`DISCORD_PROXY`/`SLACK_PROXY`/`TELEGRAM_PROXY`/`MATRIX_PROXY`/
  `WHATSAPP_CLOUD_PROXY`/`SIGNAL_PROXY`/`MATTERMOST_PROXY`/`TEAMS_PROXY` > configured `proxy_url` >
  `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`), scheme validation (http/https/socks5/socks5h),
  `NO_PROXY` matching (wildcards, leading-dot/domain suffixes, host:port), mandatory loopback
  bypass, credential redaction in logs/errors, and reqwest `ClientBuilder` wiring for all eight
  HTTP adapters. Config `proxy_url` rebuilds the client in Telegram, Discord, Slack, Matrix,
  Signal, Mattermost and Teams.

### Telegram (`crates/gateway/src/telegram/format.rs`)
- Markdown -> MarkdownV2 conversion for bold/italic/strikethrough/spoiler, inline code, fenced
  code blocks, links with balanced parentheses and safe URL schemes, plus full MarkdownV2
  escaping. Applied to `sendMessage`, `editMessageText` and `sendMessageDraft` only when actual
  markup is present and the converted body fits the UTF-16 message cap; plain bodies stay
  byte-identical without `parse_mode`. Toggle via `format_markdown` /
  `TELEGRAM_FORMAT_MARKDOWN`.

### Discord (`crates/gateway/src/discord/commands.rs`)
- `DISCORD_ALLOW_BOTS` / `allow_bots` modes `none|mentions|all` (declared in `authz_names` as the
  bot authz env too) with mention gating for peer bot/webhook authors and `is_bot` provenance.
- Opt-in auto-threading (`auto_thread` / `DISCORD_AUTO_THREAD`): derives a bounded thread name
  from message content (mention/role/channel tokens stripped), creates a thread anchored on the
  mention message, rewrites the event source to the thread, records bot thread participation and
  exposes `rename_thread`.
- Global slash-command registry sync: semantic canonicalization, diff plan that deletes obsolete
  commands first, PATCHes only name/description/options changes, upserts creates and
  permission/context/install changes, skips unchanged commands, and `sync_slash_commands` REST
  execution with summary counters.

### Slack
- Assistant lifecycle handling for `assistant_thread_started` and
  `assistant_thread_context_changed`: caches workspace/thread/user/context metadata, sends
  configured `suggested_prompts` through `assistant.threads.setSuggestedPrompts`, and sets the
  assistant thread title once from the first non-command user message through
  `assistant.threads.setTitle` (whitespace normalization, 80-char cap, per-thread dedupe,
  `assistant_thread_titles` / `SLACK_ASSISTANT_THREAD_TITLES`).

### Matrix (`crates/gateway/src/matrix/html.rs`)
- Outbound Markdown -> `org.matrix.custom.html`: safe allowlist HTML sanitizer, escaped text,
  code fences/inline code, emphasis/strike, safe-scheme links, blockquotes and LaTeX
  `$...$`/`$$...$$` expansion to `data-mx-maths` (skipped inside code). `m.text` and `m.replace`
  edits carry `format`/`formatted_body` only when markup changes the rendered HTML, preserving
  plain-body behavior.
- Joined-room display-name resolution from `m.room.name`, then `m.room.canonical_alias`, applied
  to normalized source `chat_name`.
- Authorized invite auto-join from `rooms.invite`: inviter authorization runs through the shared
  authz allowlist (fail-closed), threads/messages stay untouched, `is_direct` invites best-effort
  update `m.direct`, and `auto_join_invites: false` disables the path.

### WhatsApp Cloud
- Inbound text-readable documents (`.txt`, `.md`, `.csv`, `.json`, `.xml`, `.yaml`, `.yml`,
  `.log`, `.py`, `.js`, `.ts`, `.html`, `.css`, <=100 KiB) have their content prepended as
  `[Content of name]: ...` after authorized normalization; slash-command captions skip inlining,
  and document captions that are commands preserve `MessageType::Command`.

### Signal (`crates/gateway/src/signal/rate_limit.rs`)
- Deterministic fake-clock attachment token-bucket scheduler (capacity 50, default 1 token / 4 s,
  max 32 attachments per RPC, estimate/acquire/report/feedback/state) wired into media sends:
  validated successes deduct tokens, 429 feedback empties/calibrates the bucket, and
  `send_multiple_images` batches attachments in chunks of 32 with scheduling, invalid-image
  skipping and one rate-limited retry.

### Mattermost
- `send_multiple_images` uploads each image once and posts chunks of at most 5 `file_ids` with
  newline-joined alt captions, falling back to text link replies for refused remote links and to
  per-image `send_media` when a batch post fails.

### Teams
- Adaptive Card approval and clarify prompts (`send_approval`, `send_clarify`,
  `retire_approval_card`) with `Action.Execute` payloads, command preview storage and card
  tracking. `adaptiveCard/action` invokes are authorized fail-closed by
  `TEAMS_ALLOWED_USERS` / `TEAMS_ALLOW_ALL_USERS` (default deny), resolve live
  `ApprovalRegistry` / `ClarifyRegistry` waiters with authority checks, show resolved or expired
  cards, and support clarify "Other" text capture.

### Webhook
- Route `skills` injection: the first resolvable profile skill is rendered as the shared loaded
  skill block (`SkillsTool` sandboxed lookup) with the rendered event prompt as the user
  instruction; missing skills fall through to the untouched prompt, and `cron_job` routes skip
  injection.
- Cross-platform delivery and `deliver_only` fall back to the profile's persisted `home_channel`
  (chat + optional thread) when `deliver_extra` has no `chat_id`.

## Tests
- Deterministic unit/loopback/fake-API coverage: proxy precedence/redaction/NO_PROXY; Telegram
  MarkdownV2 formatting and config toggle; Discord allow-bots gating, auto-thread creation/rename
  and command sync diff/REST order; Slack assistant lifecycle prompts/title; Matrix HTML/TeX/
  sanitizer, room names, invite authorization/join/disable; WhatsApp document inlining and command
  caption; Signal fake-clock scheduler and 32-attachment batches; Mattermost 5-file batches;
  Teams Adaptive Card approval/clarify invoke authorization/expiry/default deny; webhook skills
  injection and home-channel fallback.

---

# Gateway router and messaging depth extension (bounded)

This slice closes the remaining router-side gaps against upstream `gateway/run_inbound.py`,
`gateway/run_busy.py`, `gateway/bot_loop_guard.py`, `gateway/run_inbound_unauthorized.py`,
`gateway/inbound_reply_context.py`, `gateway/session.py`/`session_persistence.py` and
`crates/sqlite` while preserving existing gateway authz/session ownership/transport behavior.

## Implemented

### Slash commands (`crates/gateway/src/router.rs`)
- Added `/status` (session id/key, model/provider including session override, running/queued state,
  approval mode and pending count), `/model` (show, `/model <name> [--provider <slug>]`,
  `/model reset`; non-secret override persisted in the route index and applied by
  `AgentTurnRunner` through `TurnRoute`), `/approvals [manual|smart|off]` (persistent profile
  approval mode via `profile_config::set_approval_mode`), `/help`, `/whoami` and `/version` beside
  the existing `/new`, `/reset`, `/stop`, `/queue`, `/steer`, `/approve`, `/deny` and `/rollback`.
- `/model` overrides survive router restarts via `RouteEntry.model_override`; `/new`/`/reset` and
  auto-resets clear the override. The API-only run path keeps its own `TurnRoute` unchanged.

### Reply/media context (`crates/gateway/src/inbound_context.rs`)
- Inbound turn text prepends upstream-style reply pointers (`[Replying to...: "..."]`), including
  the cron-delivery reference-only framing, own-message wording and `<TOOLCALL>` markup redaction.
- Attachment context notes cover documents/text documents/binary extraction guidance, images,
  audio, voice and video, using sanitized display names and cached paths; media-only messages now
  produce a non-empty turn instead of being dropped. Telegram/Discord mark replies to the bot's own
  message (`reply_to_is_own_message`); WhatsApp Cloud inlined document text keeps its inlined note.

### Idle/daily reset policy (`crates/gateway/src/settings.rs`, `routes.rs`)
- Parses top-level or `gateway.session_reset` (`mode: none|idle|daily|both`, `idle_minutes`,
  `at_hour`, `notify`, `notify_exclude_platforms`), default `none`.
- On an idle user turn the router evaluates the route's persisted activity timestamp, rotates the
  session with `was_auto_reset`/`auto_reset_reason`/`prev_session_id`/`reset_had_activity`
  bookkeeping, prepends the upstream system note to the new turn when the policy / platform allows
  it, and posts the auto-reset notice (policy `notify` + `reset_had_activity` + platform not in
  `notify_exclude_platforms`).
- Note: pinned upstream `403e2102` retired core timer resets (it warns that `session_reset` is
  ignored and points at the `hermes-session-reset-policy` plugin). This port keeps the legacy
  policy as an explicit opt-in bounded feature; default behavior matches upstream (`none`).

### `sessions.json` route store/migration (`crates/gateway/src/routes.rs`)
- Primary atomic route index remains `<profile>/sessions/gateway_routes.json` (with durable pending
  events), now mirrored to upstream-compatible `<profile>/sessions/sessions.json`
  (`_README` sentinel + `session_key`/`origin`/`model_override` entries; `gateway.write_sessions_json`
  honours disabling the mirror).
- On open, missing keys are imported from an existing upstream `sessions.json` (including
  `origin` fields, lowercase `chat_type`, auto-reset bookkeeping and sanitized `model_override`);
  secrets (`api_key`/`api_mode`) are never written to either file. Session deletion scrubs both
  indexes.

### Durable admission FIFO (`crates/sqlite/src/gateway_admission.rs`, router)
- New SQLite `gateway_admissions` table in `sessions.sqlite3`: global `seq` FIFO ordering,
  `queued`/`running`/`done`/`cancelled` states with outcomes, `ADMISSION_QUEUE_MAX = 32` queued cap
  per session, exact active `message_id` replay and conflicting-payload refusal, bounded terminal
  history, running->queued recovery and per-session cancellation.
- Router records every admitted event before queuing/running it, rejects overflow with
  `QUEUE_FULL_REPLY` and id conflicts with `ALREADY_ADMITTED_REPLY`, marks started/steered/settled
  rows, cancels rows on `/stop`/`/new` and replays boot resumption in global FIFO order (legacy
  route-file pending events remain the fallback). `/steer` continues to inject into the running
  turn through `SteerQueue`; unsurrendered steer guidance is requeued.

### Bot loop guard and `*_ALLOW_BOTS` (`crates/gateway/src/bot_loop_guard.rs`, `authz.rs`)
- Ports `GatewaySettings.bot_loop_guard` (`enabled`, `max_events`, `window_seconds`,
  `cooldown_seconds`, `max_hops`, `bot_replies_expect_reply`) with a deterministic-clock
  `BotLoopGuard`: sliding-window budget + cooldown, chain rules (human resets, hop cap, repeated
  asks, reply-to-reply unless `bot_replies_expect_reply`), billing/auth hold/release/settle, and
  `configured_bot_user` (`platforms.<name>.extra.bot_users` list/CSV).
- Router marks configured `bot_users` as bots before authz and applies the guard after authz; bot
  replies call `note_reply`; turn errors classify into billing/auth holds.
- Telegram declares `TELEGRAM_ALLOW_BOTS` (`allow_bots_env`), and authz admits bots through
  `{PLATFORM}_ALLOW_BOTS`/YAML `allow_bots` or chat-scoped group allowlists before the bot denial
  (matching upstream `_chat_scoped_grant`; existing human allowlist/suppression behavior preserved).

### Home-channel owner notices (`crates/gateway/src/unauthorized.rs`, router)
- Ignored unauthorized DMs log the upstream owner hint (sanitized sender name, allowlist env and
  profile paths) and post `⚠️ <hint>` once per `(platform, user_id)` per process to that platform's
  configured `home_channel` (with thread metadata), skipping when no home exists or the stranger's
  chat is the home chat. No pairing state is created for ignored senders.

### Existing approval/clarify live binding
- The existing live Telegram/Discord/Slack approval-card and clarify-button waiters
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`) remain wired; router changes preserve their
  resolution/cancel/retire paths and tests. Slash-command confirmation callbacks remain local
  decisions (no Rust slash command currently uses the upstream destructive `/reload mcp` confirm
  flow).

## Tests
- `crates/gateway/src/bot_loop_guard.rs`: settings/configured bots, budget tripping/cooldown/expiry,
  chain hops/duplicates/reply rule, billing/auth hold/reset and release.
- `crates/gateway/src/inbound_context.rs`: reply pointers, cron framing, markup redaction, document/
  media notes, attachment ordering and media-only turns.
- `crates/gateway/src/settings.rs` + `routes.rs`: policy parsing/evaluation, mirror read/write and
  legacy migration (secret stripping), model override persistence/sanitization, auto-reset fields.
- `crates/gateway/src/unauthorized.rs`: hostile-name neutralization and bounded first-seen LRU.
- `crates/gateway/src/router/tests.rs`: `/status`/`/model`/`/approvals`/`/help`/`/whoami`/`/version`,
  model override reaching `TurnRequest`, reply/media context in turn text, idle-policy rotation +
  notice + system note, bot budget/human bypass, owner home-channel notice once, durable admission
  duplicate/conflict/queue-full and existing session/steer/clarify/approval/restart tests.
- `crates/sqlite/src/gateway_admission.rs`: FIFO ordering, running recovery, active id replay/
  conflict/settle, queue cap/cancel and terminal retention bounds.
- `crates/gateway/src/authz.rs`: `TELEGRAM_ALLOW_BOTS` env/YAML admission and group-chat grant.

## Remaining gaps
- `/sethome` config persistence (writing nested `platforms.<name>.home_channel` while preserving
  comments) is not ported; home channels come from config/env parsing.
- `/model` supports model/provider session overrides only (no interactive model picker,
  `--global` config write-through, `--once`/reasoning flags, or provider validation); upgrade of a
  legacy route whose provider/model route is not configured errors on the next turn.
- Slack inbound replies do not resolve quoted reply text (thread root ids only), so Slack turns rely
  on thread metadata/context rather than a `[Replying to...]` pointer; Telegram/Discord/WhatsApp
  document inlining own-message detection are bounded to adapter payload flags.
- Bot loop guard settings are snapshotted at router construction (no live config hot-reload), and
  error classification for billing/auth holds is a bounded message heuristic rather than the full
  upstream error classifier. Bot pairing/grant refusal wording is unchanged.
- Auto-reset policy is applied on idle non-command user turns only (not slash commands/internal
  notifications), and does not check active background processes or platform/chat-type policy
  overrides; continuation notes beyond the inline system note are not ported. Upstream removed
  timer resets entirely (see above).
- Durable admissions store raw event JSON and support active-id replay/caps/recovery but not
  upstream's full admission authority (generations/epoch fencing, authoritative result settlement,
  `unknown` discard/retry flows, native media capture leases, queue rewrite/fold/supersede and
  hosted-room/client-specific admission fields).

---

# Messaging adapter depth: Telegram webhook/watchdog/albums plus adapter callback depth slice

Bounded depth extension across the Telegram, Matrix, Signal, WhatsApp Cloud, Google Chat, Teams,
IRC and ntfy adapters, preserving existing authz/allowlist/threading/media/approval behavior and
tests.

## Implemented

### Telegram (`crates/gateway/src/telegram.rs`, `telegram/{webhook,watchdog,network,album,format}.rs`)
- **Webhook receive mode seam**: `webhook_url`/`TELEGRAM_WEBHOOK_URL` with mandatory
  `webhook_secret`/`TELEGRAM_WEBHOOK_SECRET`, configurable host/port/path; `connect` registers
  `setWebhook` with `secret_token` + allowed updates and skips `deleteWebhook`; `listen` serves the
  configured route with constant-time `X-Telegram-Bot-Api-Secret-Token` validation, body cap,
  JSON validation and shared update/callback/media dispatch. `webhook_addr()` exposes the bound
  address once listening. Missing secret fails closed.
- **Polling stall watchdog**: pure fake-clock `PollingWatchdog` state machine (progress,
  generation age, two-probe pending-queue confirmation, conflict quiet-window banking) and listen
  integration that probes `getWebhookInfo.pending_update_count`, restarts a stalled/wedged
  `getUpdates` loop, and notes 409 conflicts. Configurable heartbeat/confirm/stall/conflict
  intervals (`polling_*_ms` / `TELEGRAM_POLLING_*_MS`).
- **Hostname-preserving fallback IPs**: `TELEGRAM_FALLBACK_IPS` / `fallback_ips` normalization
  (IPv4-only, public by default, private/loopback only with `allow_private_urls`), seed-IP cap,
  sticky attempt ordering, proxy target hosts, `bot_api_urls` normalization; JSON Bot API calls
  retry fallback clients whose resolver maps the API host to each IPv4 while keeping Host/SNI,
  primary hostname last, sticky last-good IP; fallback disabled under a proxy. `with_fallback_ips`
  test/config seam. Loopback fake-API test exercises the fallback hop without real DNS.
- **Albums/media groups**: inbound `media_group_id` buffering/debounce (`media_group_wait_seconds`)
  merging media lists and distinct captions into one event; outbound `send_media_group` using
  multipart `sendMediaGroup` in chunks of 10 with per-item policy checks, caption/reply/topic
  fields, message-id aggregation and per-item `send_media` fallback on refusal.
- **Document text inlining**: cached text-readable Telegram documents (<=100 KiB, configured text
  extensions) prepend `[Content of name]: ...` unless the caption is a slash command.
- **DM topic routing**: `direct_messages_topic_id` / `telegram_direct_messages_topic_id` metadata
  routes text, drafts and media with `direct_messages_topic_id` and suppresses `message_thread_id`;
  forum General topic `thread_id == "1"` is omitted from sends (typing keeps it).
- **MarkdownV2 blockquotes**: line-start `>` regular and `**>` expandable quote openers stay
  unescaped, expandable closing `||` is preserved only on the block's last line and escaped
  otherwise; mid-line `>` remains escaped; plain unformatted bodies still return `None`.

### Matrix (`crates/gateway/src/matrix.rs`)
- Reaction-driven approval prompts (`send_approval_card`,
  `attach_approval_registry`/`retire_approval_card`, `renders_approval_buttons`): posts the command
  with ✅ once / 🌀 session / ♾️ always / ❌ deny legend, seeds the bot reactions, resolves the live
  `ApprovalRegistry` waiter from inbound `m.reaction` events in `/sync` with allowlist authorization
  and requester/approver authority checks, refuses outsiders, redacts bot reaction controls on
  resolution/retirement and posts timeout/cancel notices. Inbound reaction events are deduped and
  scoped to the prompt room/event.

### Signal (`crates/gateway/src/signal.rs`, `signal/sse.rs`)
- Optional SSE inbound transport (`receive_mode: sse` / `SIGNAL_RECEIVE_MODE`): authenticated
  `/api/v1/events?account=...` streaming with line-buffered SSE decoder (keepalive comments count
  as activity, `data:` JSON envelopes reuse envelope dedup/filtering), bounded reconnect backoff
  (`sse_retry_initial_ms`/`sse_retry_max_ms`), fatal 401/403 bail, and a fake-clock-testable
  `SseHealth` stale monitor that probes `/api/v1/check` and reconnects on daemon failure.
  Polling remains the default.
- Inbound attachment download failures/oversized attachments now append a bounded
  `[Signal attachment notice]` block to the event body instead of silently dropping attachments.

### WhatsApp Cloud (`crates/gateway/src/whatsapp_cloud.rs`)
- Interactive prompts and live waiters: `send_approval` (Approve/Deny buttons bound to a live
  approval card/request), `send_clarify` (<=3 choices quick-reply buttons, 4+ list rows with Other;
  multi-select/empty uses the numbered text fallback), bounded per-chat prompt state, inbound
  `cl:`/`appr:` button/list tap routing with allowlist authorization, stale-tap text fallback,
  live `ApprovalRegistry`/`ClarifyRegistry` resolution, Other -> `mark_awaiting_text`, refusal/
  expiry replies and card retirement notices. Claimed taps record wamid dedup so retries cannot
  re-dispatch button titles.
- `Retry-After` / Meta `x-business-use-case-usage` header parsing (max positive
  `estimated_time_to_regain_access` minutes -> retry seconds) wired into Graph error mapping.

### Google Chat (`crates/gateway/src/google_chat.rs`)
- Cards v2 approval and clarify prompts (`send_approval_card`, `send_clarify_card`,
  `retire_approval_card`, `retire_clarify_card`) plus `CARD_CLICKED` handling in the HTTP event
  handler and `handle_card_action`: native Chat API and Workspace Add-on action shapes, allowlist
  authorization fail-closed, live approval/clarify registry resolution with authority checks,
  Other text capture, invalid/expired decisions, original card text patch on resolution/retirement.
- Streaming drafts: `send_draft` creates a message on the first frame and patches the same message
  for later frames (bounded draft map; 404 drops stale mapping and recreates); capability advertises
  draft streaming.
- Proxy bootstrap via `GOOGLE_CHAT_PROXY` / `proxy_url` (and rebuilt verifier/client when config
  supplies `proxy_url`).

### Teams (`crates/gateway/src/teams.rs`)
- Streaming drafts: `send_draft` creates a message activity on the first frame and PUTs the same
  activity id for later frames (bounded draft map; 404 recreates; markdown text); capability
  advertises draft streaming.

### IRC (`crates/gateway/src/irc.rs`)
- Bounded automatic reconnect loop after unexpected disconnect with configurable exponential
  backoff (`auto_reconnect`, `reconnect_initial_ms`, `reconnect_max_ms`), clearing state and
  re-registering/joining on reconnect while cancellation exits cleanly.
- Comma-separated channel JOIN in one line, optional `nickserv_settle_ms` delay and configurable
  inter-chunk flood pacing (`send_delay_ms`, default 300ms, only between chunks).

### ntfy (`crates/gateway/src/ntfy.rs`)
- Message-id dedup now has a configurable TTL (`dedup_window_ms` / `NTFY_DEDUP_WINDOW_MS`, default
  300s) with fake-clock `normalize_event_at`, keeping the bounded FIFO cap.
- Configurable reconnect backoff schedule (`reconnect_backoff_ms` / `NTFY_RECONNECT_BACKOFF_MS`)
  and proxy bootstrap (`NTFY_PROXY` / `proxy_url` / `NTFY_PROXY_URL`) with proxy credential
  redaction in errors.

## Tests
- Telegram: webhook config/secret/HTTP server auth + update dispatch, fallback IP normalization/
  attempt order + loopback fallback client, watchdog fake-clock state machine + pending-probe
  restart loop, album merge/debounce + outbound `sendMediaGroup` upload/fallback, document text
  inlining, DM topic routing/General omission, blockquote MarkdownV2.
- Matrix: reaction approval prompt resolution/authority refusal/control redaction/retirement.
- Signal: SSE decoder/health fake-clock, loopback SSE listener dispatch, attachment failure notice,
  SSE config parsing.
- WhatsApp Cloud: interactive clarify/approval tap resolution + authz + state/retire, retry-after
  and business-use-case header parsing.
- Google Chat: card action approval/clarify/Other/authz/retirement, streaming draft create/patch,
  existing config/format/card tests.
- Teams: streaming draft create/edit/recreate on 404.
- IRC: reconnect loop against a loopback server that drops the first connection, config parsing/
  pacing/multichannel.
- ntfy: dedup TTL with fake clock, backoff/proxy config parsing and credential redaction.

## Remaining gaps
- Telegram: inbound `edited_message`/`message_reaction` platform-event triggers are normalized
  and dispatched through the authorized gateway `gateway_platform_event` hook boundary (observer
  only, not agent turns); DM topic creation/lane persistence and stale-topic binding pruning are
  not ported; document inlining covers configured extensions only; live slash-confirm callbacks and
  pairing-store callback authorization remain as noted above; rich formatted messages
  (`sendRichMessage` / MarkdownV2 entity splitting) are not ported.
- Matrix: end-to-end encryption/Olm/Megolm, encrypted media, cross-signing, catch-up replay
  windows/checkpoint persistence, proxies beyond `proxy_url`/env and named-group DM conflict rules
  remain open; reaction-driven model/choice pickers now ship (see
  `docs/parity/PLATFORM_EXTENSIONS_GAPS.md` slice 4).
- Signal: daemon lock/health-monitor jitter parity (SSE health probe is bounded, no SSE event
  reconnection jitter), AAC->M4A remux, full attachment error notice parity for authorization
  failures, typing stop RPC and profile/group display-name caches remain open.
- WhatsApp Cloud: group chats, templates, voice-note transcoding, shared ingress/profile prefixes
  and full upstream interactive-list copy/state details remain open.
- Google Chat: Cloud Pub/Sub pull inbound, per-user OAuth `media.upload`/`/setup-files` token store,
  visible typing cards, persisted thread/bot-id caches, ADC fallback and proxy error-helpers beyond
  client wiring remain open.
- Teams: meeting-summary incoming-webhook/Graph writer, file-consent/SharePoint uploads,
  typing-indicator clearing and proactive conversation references remain open.
- IRC: live TLS integration tests, standalone out-of-process sender and scoped credential identity
  lock remain open; NickServ settle defaults to 0ms for fast tests.
- ntfy: attachment/thread primitives do not exist upstream; standalone sender remains open.

---

# Discord interactive prompts and approval/Slack follow-up slice

Bounded follow-up on branch `feat/discord-slack-extensions-depth`; full details and remaining gaps
are tracked in `docs/parity/PLATFORM_EXTENSIONS_GAPS.md` and `docs/parity/GATEWAY_APPROVAL_PARITY.md`.

## Implemented

### Discord (`crates/gateway/src/discord/{model_picker,vault_code,interactions,recovery}.rs`, `discord.rs`)
- **Model picker**: two-stage provider -> model `string_select` cards with up to 3 partitioned
  model selects (75 models), Back/Cancel, requester binding, bounded per-message state, visible
  expiry, async model-switch callback with webhook PATCH final edit and recorded `model_picker`
  decisions.
- **Vault-code modal**: author-only button opens a Discord modal (callback type 9); modal submit
  (interaction type 5) validates author/expiry/input, passes the trimmed code only to the submit
  callback, retires the card and never echoes or logs the code.
- **Approval cards**: optional sorted numeric owner mentions (`approval_mentions` /
  `DISCORD_APPROVAL_MENTIONS`) with explicit `allowed_mentions.users`, shared deadline line,
  Deny-only truncation notice for commands over the 2000-char cap, and message-PATCH retirement
  fallback when a resolved click's interaction edit fails.
- **Private archived thread recovery**: missed-message scans list both public and private archived
  child threads (bounded, deduplicated, refused private listing ignored).

### Slack (`crates/gateway/src/slack.rs`)
- Non-requester approval clicks post an ephemeral thread-scoped refusal and leave the request
  pending; shared cards include the deadline line; over-cap approval commands render a Deny-only
  card with a cut notice.
- Configurable replay dedup TTL via `SLACK_DEDUP_TTL_SECONDS` / `dedup_ttl_seconds` (bounded to 7
  days, default 3600s) with an injectable-clock helper for deterministic expiry tests.

### Shared approval (`crates/gateway/src/approval.rs`)
- `format_approval_deadline` and `ApprovalCard::deadline_line` share the timeout wording between
  native Discord/Slack cards and the typed text fallback.
- Durable pending-approval projections, identical-request coalescing and `approval_actor`
  admin/slash-policy + `approvers_only` checks are implemented across messaging, Discord, Slack
  and Telegram resolution (`docs/parity/GATEWAY_APPROVAL_PARITY.md`).

## Tests
- Deterministic loopback/fake-API/fake-clock tests for Discord model picker drill-down/partition/
  refusal/expiry, vault-code modal author/forged/late/expired/code-non-disclosure, approval mentions
  and deny-only/deadline cards, click callback failure retirement, private archived thread recovery,
  Slack ephemeral refusal, deny-only/deadline cards and dedup TTL parsing/expiry.

## Remaining gaps
- Discord model-picker expensive-model confirmation, plan/usage labels beyond `model_labels`, and
  `approvals.discord_prompt_timeout` UI timers remain open (shared approval registry timeout still
  retires cards).
- Slash-confirm decisions remain local-only; denial breakers, durable live-waiter reattachment
  and voice-channel playback remain open as listed in the platform docs.

---

# Remaining gateway platform adapters depth slice (WhatsApp bridge, LINE, SimpleX, BlueBubbles, Buzz, Photon, Raft, A2A, MS Graph)

Bounded port of the remaining platform adapter cores from the documented platform gaps at
upstream `403e2102`. Existing Telegram/Matrix/Signal/WhatsApp Cloud/Google Chat/Teams/IRC/ntfy/
Discord/Slack adapters and tests are preserved. New modules are registered in
`PlatformRegistry::with_builtin`, accepted through `GatewaySettings` `gateway.<name>` shorthand,
selected by `serve::platform_enabled` from config-only credential blocks, included in delivery
target parsing/ledger target lists, CLI dump/status env detection and cron/dashboard delivery
platform lists.

## WhatsApp bridge (`crates/gateway/src/whatsapp_bridge.rs`, platform id `whatsapp`)
- Config parsing from `platforms.whatsapp` / `whatsapp` with `WHATSAPP_*` env fallbacks: bridge
  host/port/url, persisted per-session `.bridge-token` (atomic 0600 file, minimum length, rotation
  helper), session/profile root, DM/group policy (`pairing`/`allowlist`/`disabled`/`open`),
  allowlists (config presence wins over env), group policy/allowlist, mention/free-response settings,
  read receipts, reply prefix/mode, poll interval and health timeout.
- Authenticated loopback bridge IPC: fresh-challenge `/auth-proof` HMAC-SHA256 proof check before
  any bearer is sent, then bearer `/health`; a wrong-proof/foreign listener fails closed. Polling
  `GET /messages` with a deterministic `poll_once` seam; bridge HTTP sends/edit/media/poll/typing/
  read/chat-info with error-kind classification and token redaction.
- WhatsApp behavior: JID/device/LID normalization and mention-JID validation, broadcast/newsletter
  drops, WhatsApp markdown conversion (code/fence protected, bold/italic/strike/headers/links),
  reply-prefix-aware chunking/continuation ids, reply-to first chunk, owner-reply prefix, quoted
  media cache-root allowlisting, media policy validation on outbound files, native clarify polls
  with text fallback and read receipts for admitted messages.

## LINE (`crates/gateway/src/line.rs`)
- Config/env parsing (`LINE_CHANNEL_ACCESS_TOKEN`, `LINE_CHANNEL_SECRET`, host/port/path,
  `LINE_PUBLIC_URL` and tunable API/data bases for loopback tests, three allowlists, slow-response
  copy/threshold, body cap).
- HMAC-SHA256 base64 `X-Line-Signature` verification (constant-time, refuses empty secret),
  1 MiB body cap, health endpoint, authenticated short-lived `/line/media/<token>/<name>` server
  restricted to profile/temp roots, webhook event dedup, self-userId filtering, users/groups/rooms
  allowlist gate.
- Inbound text/image/video/audio/file/sticker/location normalization with media download through
  the data API and profile cache; reply-token stash (50 s TTL) preferred over Push, five-bubble
  batching, markdown stripping preserving URLs and 4500-char chunking; RequestCache
  PENDING→READY→DELIVERED/ERROR state machine, Template Buttons postback builder and chat-bound
  postback delivery with Push fallback; loading indicator (DM only) and prefix-derived chat info.
- Gaps: automatic slow-response timer/typing heartbeat, reply-token platform lock/multiplex profile
  prefixes, dual-stack default bind, outbound video preview image generation, live gateway approval
  waiters from postback buttons.

## SimpleX (`crates/gateway/src/simplex.rs`)
- Config/env parsing (`SIMPLEX_WS_URL`, auto-accept, group allowlist, message/chunk and command
  timeout, extra allowlist fields).
- WebSocket client to the `simplex-chat` daemon with JSON command writes, correlation replies,
  bounded echo corr-id tracking, contact-request auto-accept (`/accept`), direct/group
  `/freceive` authorization, deferred voice/file transfer tracking (`rcvFileComplete`), structured
  `/_send @id|#group json ...` text/media/voice/image commands, file existence checks and
  `MEDIA:` tag extraction.
- Gaps: reconnect loop/health monitor, text debounce batching, image PNG/thumbnail conversion,
  Text/JSON echo correlation replies for fire-and-forget text, attachment rate-limit pacing and
  contact/group directory formatting parity.

## BlueBubbles (`crates/gateway/src/bluebubbles.rs`)
- Config/env parsing and URL normalization, password-exact semantics (whitespace-only unset),
  webhook listener with query/header password constant-time auth, JSON + form-encoded payload
  parsing, health endpoint, ping/server-info connect probe, webhook register/reuse/unregister.
- Inbound normalization: nested/list/message payload records, self/tapback filtering, mention
  patterns and leading-mention cleaning, group gate before attachment download, authorized-only
  attachment download into the profile media cache (closed image/audio extension maps), quoted
  reply metadata, read receipts for authorized senders, private-API typing/read actions.
- Outbound: paragraph splitting + 4000-char chunking, strict chatIdentifier/identifier → GUID
  resolution (never participant-only matches, bounded LRU, no negative caching), private-API reply
  fields, multipart attachment upload (voice `isAudioMessage`), media policy validation, error
  redaction.
- Gaps: Webhook restart/replay sweeps, voice-memo spoken-wake-word transcription gate, outbound
  tapbacks, server contact cache expiry, auto-read timing.

## Buzz (`crates/gateway/src/buzz.rs`, `buzz/nostr.rs`)
- Nostr identity primitives: bech32 npub/nsec encode/decode with checksum validation, BIP-340
  Schnorr signing (matched to the official vector 0), NIP-42 AUTH event builder with optional
  owner-attestation tag, user-ref normalization; central authz now matches npub allowlist entries
  to hex senders.
- Config/env resolution (env precedence, credentials-file fallback, auth-tag validation, CLI path
  discovery with bounded subprocess env), CLI JSON plumbing, connect identity/channel discovery and
  history seeding, poll sweep seam + poll loop, NIP-42 WebSocket transport with AUTH/OK handling,
  REQ subscriptions for chat + forum kinds (9/45001/45003) and membership events, CLOSED restricted
  channel handling, reconnect backoff.
- Inbound NIP-10 parent/thread-root anchoring, p-tag/name/npub/hex mention addressing, reply-to-own
  wakeups, DM latch, allowlist/reaction-only filtering, imeta parsing (https/size/digest/filename
  bounds), origin+integrity checked attachment caching, mixed-kind document semantics, CLI send
  retry ladder (mention drift, unresolved presentation mention, self mention), reply-mode off/thread
  routing, edit/delete/reaction commands, local media uploads with policy checks.
- Gaps: durable per-channel cursor persistence, relay-media localization through the CLI `media
  get`, display-name/member TTL caches, WebSocket discovery loop, standalone cron sender, orphan
  process ownership locks.

## Photon (`crates/gateway/src/photon.rs`)
- Config/env parsing (project creds, sidecar bind/port/url/token, allowlists, mention patterns,
  markdown/reactions switches, profile root, max inline attachment/message sizes), E.164 helper.
- Sidecar NDJSON inbound stream with auth header, reconnect backoff, message-id dedup window,
  reply unwrapping/sent-text quote fallback, own-message reaction routing, read/receipt drop,
  poll votes, rich-link preview suppression, group mention gating and mixed group normalization,
  inline base64 attachment/voice decoding into the profile cache with size caps.
- Outbound sidecar calls `/send` (markdown vs plain/URL stripping, truncation),
  `/send-richlink` with failure fallback, `/send-attachment` with policy validation, `/send-poll`
  clarify with text fallback, `/typing` cooldown/stop, `/react`/`/unreact`, processing lifecycle
  👀→👍/👎 when enabled, structured retryable/permanent error classification, sent-text/ID caches.
- Gaps: Node sidecar spawning/supervision/dependency install, device-code dashboard login CLI and
  auth.json persistence, U+FFFC attachment wait window, relay-media/message effects.

## Raft (`crates/gateway/src/raft.rs`)
- Config/env parsing, auto-generated bridge token when unset (blank token never authorizes),
  loopback HTTP endpoints: public `/health`, token-authenticated `/wake` (content-free recursive
  validation, size cap, invalid JSON/payload errors, not-ready 503, delivery-id extraction, fixed
  wake prompt event), `/activity` (strict allowed-field/schema/scalar/duration/boolean/content
  validation, truncation) and `/activity/drain` (`max` clamp, dropped counter, drain schema),
  bounded at-most-once queue.
- Gaps: spawning/terminating the `raft agent bridge` child process, host session/tool telemetry
  hooks, scope-aware `RAFT_PROFILE` resolution and orphan-process supervision.

## A2A (`crates/gateway/src/a2a.rs`, `a2a/protocol.rs`, `a2a/security.rs`)
- Config/env parsing (bearer/per-peer tokens, trusted peers, allow-all, requested/bind host
  safety, port, agent name/description/toolsets, public URL, push secret, reply timeout, ping-pong
  cap, rate limit, private callback opt-in).
- A2A v1.0 protocol helpers: Agent Card (supportedInterfaces, capabilities, bearer security),
  toolsets→skills, JSON-RPC result/error framing, SendMessage response wrapping, Task/Message/SSE
  builders, v1/v0.3 part text extraction, scoped in-memory TaskStore with push-config CRUD, orphan
  sweep, TurnTracker, sliding-window RateLimiter, Metrics.
- Security: no-token loopback bind, token + explicit host remote bind, constant-time peer/shared
  auth, trusted-peer fail-closed gate, browser-origin POST refusal in localhost mode, inbound
  injection defanging + privacy framing, outbound credential/email redaction, HMAC push signature
  (Python-sorted JSON), loopback/public Host header validation, literal-address callback guard.
- HTTP JSON-RPC surface with Host/auth/version/params/rate/trust gates: `SendMessage`/`message/send`,
  `SendStreamingMessage`/`message/stream` (SSE submitted→working→artifact/status→done),
  tasks get/list/cancel/subscribe, push-config create/get/list/delete; FIFO per-context task
  replies wired to `send()` (metadata absent treated as final for the Rust router; explicit
  `notify:false` ignored), `on_processing_complete` failure resolution, input-required marker
  mapping, anti-loop rejection, orphan transition metrics.
- Gaps: multi-agent served/forwarded profile routing and tenant scoping, outbound A2A client
  tools, conversation JSONL persistence/durable retry dedup, orphan watchdog background thread,
  card-signature JWS verification, DNS-pinned callback fetches, audit JSONL.

## MS Graph webhook (`crates/gateway/src/msgraph_webhook.rs`)
- Config/env parsing (host/port/paths, accepted resources, client state, receipt cap, body cap,
  source CIDR list, prompt template), host-public detection and fail-closed source allowlist.
- Listener: `/health` counters, GET validationToken echo (bare GET 400), POST validationToken echo,
  body cap, JSON `value` list validation, source IP/CIDR enforcement through ConnectInfo, resource
  prefix/`*` normalization, timing-safe clientState check (non-ASCII safe), FIFO id receipt dedup,
  rendered/default prompt event with sha1 fallback message id and internal `webhook` chat type,
  accept/duplicate 202, forged-only 403, malformed/other 400, template dotted-key substitution.
- Gaps: Teams meeting pipeline selection/unbound warning handoff, durable session-authority
  admission/queue commit, external plugin notification scheduler injection.

## Tests
- `cargo test -p hermes-gateway --lib` (includes new deterministic module tests): LINE signature/
  source/allowlist/RequestCache/markdown/chunk/loopback webhook reply+push+postback+media; SimpleX
  loopback WebSocket send/commands/inbound/group gating/authorized `/freceive`/deferred voice;
  BlueBubbles config/webhook classification/strict GUID resolution/private reply/multipart/media
  mention+authz/read receipts; Buzz BIP-340 vector/bech32/config/CLI poll dispatch/thread+dedupe/
  send retry ladder/edit/delete/reactions + loopback NIP-42 WebSocket auth/subscription/event;
  Photon config + loopback sidecar NDJSON normalization (dedup, poll, group gate, inline voice,
  grouped payload, reply quote, reactions) + outbound send/richlink fallback/policy media/poll/
  reactions/typing/error mapping; Raft content detection/activity validation/queue bounds/loopback
  wake+activity auth+size; A2A protocol store/metrics/security tests + loopback card/auth/
  SendMessage/tasks/push/stream/cancel/anti-loop/input-required; MS Graph CIDR/template/config/
  loopback validation/auth/dedup/resource/health/oversize/public-bind; WhatsApp bridge
  JID/policy/LID alias/markdown/prefix + auth-proof/health failure + loopback poll normalization/
  media owner/read receipts + send/edit/media/poll/clarify/typing; plus registry/serve/delivery/
  authz wiring tests.

## Cross-platform seams and non-upstream test hooks
- Loopback test overrides: LINE `api_base`/`data_base`, SimpleX `ws_url`, BlueBubbles
  `server_url`, Photon `sidecar_url`, Buzz `relay_url` + `cli_path`, WhatsApp `bridge_url`
  (default loopback bridge IPC), Raft/A2A/MS Graph `host=127.0.0.1` + port 0. A2A
  `allow_private_callback_urls` is an explicit loopback push-callback test/dev opt-in; defaults
  remain fail-closed.
- Shared helpers in `crates/gateway/src/platform_support.rs` cover config coercion, list parsing,
  HTTP error classification, mention-pattern compilation, markdown stripping and secret redaction.

---

# Outbound delivery, dead-target suppression and `hermes send` depth slice 2

Bounded depth extension across outbound delivery routing, the CLI send command, media metadata and
partial-delivery semantics, preserving existing adapter transports and tests.

## Implemented

### Dead-target registry (`crates/gateway/src/dead_targets.rs`, `delivery.rs`, `messaging.rs`)
- New persistent `DeadTargetRegistry` at `<profile>/gateway/dead_targets.json` (best-effort atomic
  JSON writes, corrupt/malformed entries degrade to in-memory state, 200-char reason truncation,
  case-insensitive platform/trimmed chat keys).
- `DeliveryRouter` accepts an injectable registry (`with_dead_targets`): known-dead targets are
  short-circuited before the send closure with `target previously confirmed unreachable`; whole-chat
  `forbidden`/chat-level `not_found` failures mark the target dead while thread/topic/sub-chat
  not-found never marks the parent chat; successes clear the flag. `deliver_cron`,
  `deliver_cron_async`, `retry_cron_due` and `retry_cron_due_async` share the same policy and mark
  dead-target failure rows abandoned in the durable ledger.
- `GatewayMessenger` accepts the registry (`with_dead_targets`); `serve::configured_messenger`
  installs the profile-local registry so cron/webhook/delivery bridge sends skip known-dead chats,
  mark newly dead ones from adapter errors and self-heal on success.

### Silence-narration suppression (`delivery.rs`, `messaging.rs`, `settings.rs`)
- Ported upstream `_is_silence_narration` (length-guarded `*(silent)*`, `🔇`, `.`, `…`, `No Reply.`,
  `no response`, etc.; prose/unwrapped long strings are not matched).
- `GatewaySettings.filter_silence_narration` (default true, top-level or `gateway.` key, explicit
  config opt-out) wires into `GatewayMessenger::with_silence_filter`; non-cron delivery drops bare
  silence narration pre-send while cron artifacts carrying `job_id` remain exempt (a terse cron
  output is still delivered). `DeliveryRouter::deliver_message_with` applies the same filter with
  opt-out builder `with_silence_filter`, checking dead targets first.

### Partial split delivery contract (`platform.rs`, adapters, `messaging.rs`, `delivery.rs`)
- `SendResult` gains `raw_response` (upstream shape) plus `is_partial_delivery`,
  `delivered_chunks`, `total_chunks` and `mark_partial_delivery`. Split-send failures after at least
  one delivered chunk now annotate `{"partial_overflow": true, "delivered_chunks": N,
  "total_chunks": M}` in Telegram edits, Discord, Matrix, Mattermost, Teams, WhatsApp Cloud,
  WhatsApp bridge, Google Chat, Email, ntfy, SMS and BlueBubbles.
- `GatewayMessenger` returns `partial_delivery: delivered N/M chunks before failure: ...` for split
  text/media failures and the durable cron ledger abandons partial rows instead of re-sending the
  whole payload (no duplicate visible head). `retry_not_before` never retries dead-target or partial
  delivery errors.

### Media metadata and thread/reply delivery (`platform.rs`, adapters, `messaging.rs`)
- `Platform::send_media_in` carries reply anchor + metadata (thread id, notify, job id, mentions)
  through media sends; default delegates to `send_media`. Implemented for Telegram, Discord, Matrix,
  WhatsApp Cloud, Google Chat, Slack, Mattermost, Teams, Email and WhatsApp bridge (mention JIDs and
  `replyTo` included in bridge media payloads; WhatsApp bridge text sends also forward first-payload
  mentions).
- `GatewayMessenger` artifact uploads now forward merged thread/notify/job metadata through
  `send_media_in`; text and media chunks share the same metadata block for cron/CLI sends.

### Shared outbound send module and CLI `hermes send` (`crates/gateway/src/messaging/outbound.rs`, `crates/cli/src/send_cmd.rs`, `main.rs`)
- Shared `extract_media` moved out of the cron scheduler (`MEDIA:` directives, `[[as_document]]`,
  `[[audio_as_voice]]`, path-policy drops with per-file errors; cron scheduler delegates to it) plus
  target resolution/home-channel lookup (config/env, `*_HOME_CHANNEL`, `EMAIL_HOME_ADDRESS`,
  `TELEGRAM_CRON_THREAD_ID`, Matrix `!room:server:$event`, Signal/Teams/SimpleX colon IDs, E.164
  phone platforms, Slack `user:`/`user_name:`).
- Upstream-shaped outbound result/error sanitization (`sanitize_error_text`, bounded 900-char
  adapter errors, `OutboundSendResult::to_json`), caption splitting (`_media_caption_split` rules),
  attachment kind mapping and WhatsApp mention validation/deduplication.
- `GatewayMessenger::send_outbound` chunks text against platform capabilities, sends single
  captionable media with the text as caption, otherwise sends text first then native attachments,
  forwards mentions only on the first payload, marks partial delivery, reports `media_dropped`
  partial-success failures and warns when media is omitted for text-only platforms.
- New CLI subcommand `hermes send` (`--to/-t`, positional body, `--file/-f` incl. `-`/stdin,
  `--subject/-s`, `--mention` WhatsApp-only validation, `--list/-l [filter]`, `--quiet/-q`,
  `--json`) uses the configured profile's gateway adapters via `configured_messenger`, resolves
  home channels, emits human or JSON results/warnings with upstream exit-code behavior and fails
  closed on unknown/unconfigured platforms and missing home channels.

## Tests

- `dead_targets`: mark/clear roundtrip/normalization, idempotency, persistence across instances,
  malformed/corrupt files ignored, unwritable-path in-memory fallback, profile path.
- `delivery`: silence truth table + 64-char guard, filter opt-out and dead-target precedence, dead
  target short-circuit/self-heal/sub-chat isolation, cron dead-target/partial ledger abandonment,
  `retry_not_before` None for dead/partial, existing ledger/retry/sweep tests.
- `messaging`/`outbound`: media extraction/flags/drops, caption split, attachment kinds, target
  resolution/home/env shapes, mention normalization, error redaction/bounding, JSON result shapes,
  `send_outbound` caption/mentions/thread/job metadata, partial-delivery marking, unsupported media
  failure/warning, dead-target cron short-circuit + shared text/media metadata + silence filter.
- `crates/cli/tests/send_cli.rs`: loopback Telegram Bot API end-to-end for `hermes send` home
  channel/thread, explicit target/thread, `--file`+`--subject`, piped stdin, `--json`, human/quiet
  output, `--list` text/JSON/filter errors, usage/mention/unknown/unconfigured/missing-home errors.
- Existing gateway library suite and adapter tests remain green; SMS split failure asserts the
  `raw_response` partial-overflow contract.

## Remaining gaps

- Channel-directory discovery/alias resolution, plugin target parsers/validators and standalone
  sender seams, Slack username lookup, CLI session mirroring, cron duplicate-target skip, router
  markdown-image batching and router/webhook dead-target short-circuiting are implemented in the
  slice below; standalone out-of-process senders still require a registered Rust `PlatformEntry`
  (no Python plugin discovery/loading in the CLI), Slack/Discord live channel enumeration runs only
  after adapters connect, and directory refresh is a 300 s process-local loop.
- CLI send mirrors sent text/media summaries into the target session with `role = "assistant"` using
  origin lookup (no `user_id` disambiguation beyond the existing origin probes); mentions are only
  forwarded by the WhatsApp bridge.
- Partial-overflow annotation covers adapter chunk loops listed above and the shared outbound
  helper; Slack streaming continuation and multi-image batch helpers are not annotated internally.
- Webhook durable session-authority admission ledger/per-run receipt finalization, full platform
  multiplexed webhook listeners, and the upstream plugin reload outbound-webhook bookkeeping
  remain open as before; bot-loop guard live config hot-reload and the full platform error
  classifier remain bounded heuristics.

---

# Telegram interactive controls, command menu and inline picker depth slice 3

Bounded follow-up on branch `feat/platform-interactivity-depth3` closing Telegram interactivity
and command-discovery gaps without changing existing Telegram transports, media, webhook/watchdog,
album, approval/clarify or authz contracts.

## Implemented

### Model and choice pickers (`crates/gateway/src/telegram/pickers.rs`, `picker_labels.rs`)
- `send_model_picker` posts a MarkdownV2 inline-keyboard provider list (folded with the shared
  `hermes_providers::catalog::group_providers` families and raw-cased slug preservation), and
  callback handlers drill provider -> model with paginated providers (10/page) and models
  (8/page), `◀ Prev` / `Next ▶` / page counter, Back and Cancel, full-id selection callbacks
  (`mp:/mpg:/mpv:/mg:/mm:/mc:/mb/mx`), optional requester binding from `metadata.user_id` /
  `author_id`, bounded per-chat state, visible expiry and `model_picker` decisions.
- Model button labels port `telegram_picker_labels.py`: shared namespace stripping over the whole
  catalog, middle-elision keeping head/tail with optional `model_labels` suffix chips, look-alike
  resolution around the differing span, and ordinal fallback so every button is unique.
- `send_choice_picker` renders flat `cp:<index>` buttons with `✓` current markers, applies the
  async selection callback, edits the result with MarkdownV2 -> plain fallback while dropping the
  keyboard, records `choice_picker` decisions and refuses stale/old-message taps.
- Picker state is bound to the sent message id (an older visible card cannot answer a newer picker
  in the same chat) and every tap is acknowledged before/independent of the in-place edit so a
  refused edit never leaves a spinning button.

### Inline command picker (`crates/gateway/src/telegram/inline_picker.rs`)
- Pure catalog ranking (`filter_catalog`: prefix > name substring > description, hyphen/underscore
  equivalence, leading `/` stripped), 50-result pagination with offset-scoped unique ids, argument
  carry-over (`@bot plan migrate auth` -> `/plan migrate auth`), and negative/malformed
  client-controlled offsets clamped to the first page.
- `handle_inline_query` answers `answerInlineQuery` with `InlineQueryResultArticle` rows,
  `cache_time: 10`, `is_personal: true`, and `next_offset`; authorized senders see the injected
  catalog (`with_inline_catalog`) or configured command menu, unauthorized/missing senders get an
  empty answer, and answer failures are swallowed. Polling/webhook `allowed_updates` include
  `inline_query`.

### Vault-code ForceReply capture (`crates/gateway/src/telegram/vault_code.rs`)
- `send_vault_code_prompt` posts an HTML ForceReply card (site HTML-escaped, hint clamped to 300
  chars, group selective mention link, `One-time code` placeholder) bound to the author and an
  injectable millisecond clock (`with_vault_clock_ms`, lazy expiry without timer sleeps).
- Inbound dispatch checks `consume_vault_code_reply` after authorization and before batching:
  the author's reply (or any reply to a live/ended card) is deleted, the trimmed code goes only to
  the `submit` callback, the card is retired with `✓ Code submitted` / ended notice, late replies
  to retired cards stay swallowed (bounded 512-entry retired set), delete failures and rejected
  submissions send explicit notices, and the code never appears in API payloads, edits, notices,
  decisions or logs. Other group members and unauthorized senders remain ordinary messages.

### Command menu registration (`crates/gateway/src/telegram/menu.rs`)
- Ported name sanitization (Telegram `[a-z0-9_]`, 32-char clamp with collision digit suffix),
  description Unicode-dash folding and 256-char cap, dynamic-description 40-char clamp, configured
  `platforms.telegram.extra.command_menu` parsing (`max_commands` 1..=100 default 60,
  `priority_mode` prepend/append/replace, `priority`), priority-before-cap ranking, and language +
  payload SHA-256 fingerprint.
- `set_command_menu` / `with_command_menu` register commands across the `default`,
  `all_private_chats` and `all_group_chats` scopes with per-scope failure counting (non-fatal),
  reset lazy forum registrations on fingerprint changes, and `ensure_forum_commands` lazily registers
  a race-safe `chat` scope once per forum chat on inbound forum dispatch. Configured
  `command_menu.commands` registers non-fatally after `connect`, and the configured/injected
  catalog also feeds the inline picker.

## Tests
- `crates/gateway/src/telegram/tests.rs` fake Bot API additions and loopback/fake-clock tests:
  model picker drill-down/pagination/Back/Cancel/requester refusal/old-card binding/group folding
  and failure decision, choice picker current marker/expiry/invalid index/empty choices, inline
  query authorized pagination/negative offsets/denied/missing user/failure swallow, vault-code
  author reply deletion/non-disclosure/late retired reply/group isolation/independent fake-clock
  expiry/delete-failure notice, and command menu scope registration/priority/forum lazy
  registration/race safety/scope failure counting.
- Module unit tests: picker-label namespace/middle-elision/look-alike uniqueness, inline catalog
  ranking/pagination/offset guards, command menu sanitization/clamping/priority/config bounds.
- Existing Telegram, gateway library and platform adapter tests preserved and passing.

## Remaining gaps
- Telegram rich-message (`sendRichMessage`) formatting and Telegram model-picker expensive-model
  confirmation warnings (`combined_selection_warning`) / usage-plan suffix metadata beyond
  `model_labels`/`plan_line` remain host/provider-catalog gaps.
- Inbound `edited_message`/`message_reaction` platform-event hooks, DM topic creation/rename/lane
  persistence, pairing-store-backed callback/inline/vault authorization, and CLI command-registry
  projection into the menu/inline catalog are implemented in
  `docs/parity/WEBHOOK_EMAIL_SMS_PARITY_NOTES.md` ("Depth slice 5"); DM topic setup does not send
  a seed message, and slash-confirm decisions remain local-only.

---

# Platform messaging depth slice 5 (bounded)

Bounded follow-up across Telegram, Discord, Matrix and the webhook/email/SMS surface; full details
and tests live in `docs/parity/WEBHOOK_EMAIL_SMS_PARITY_NOTES.md` and
`docs/parity/PLATFORM_EXTENSIONS_GAPS.md`.

- Telegram: `telegram/events.rs` normalizes `edited_message` (`message_edited`) and
  `message_reaction` (`reaction`) envelopes with fail-closed authorization and a
  `with_platform_event_handler` seam (polling advertises those updates only when a handler is
  installed); `telegram/topics.rs` creates/renames DM topics through `createForumTopic`/
  `editForumTopic` and persists lane bindings atomically to
  `<profile>/gateway/telegram_dm_topics.json`; callbacks/inline/vault authorization consult the
  profile pairing store; `set_process_command_catalog` projects the CLI registry into the Telegram
  menu and inline catalog at gateway startup.
- Discord: `no_thread_channels` and `free_response_auto_thread` config gates auto-threading;
  Matrix choice pickers redact seeded reactions on resolution/expiry.
- Webhook: paused profiles (`gateway.parked`) answer retryable 503 before recording deliveries;
  outbound hook registration is idempotent with per-profile force-reload/unload and durable queue
  secret re-resolution; receipt generations finalize only matching runs and stale non-terminal
  receipts recover at startup; dashboard webhook enable refuses live-session restarts and coalesces
  same-profile spawns with a restart log seam.

---

# Channel directory, target resolution and outbound reply delivery depth slice 4

Bounded messaging-core slice modelled on upstream `gateway/channel_directory.py`,
`gateway/outbound/{targets,send,senders}.py`, `gateway/mirror.py`,
`gateway/platforms/base.py::extract_images` and `gateway/dead_targets.py`, preserving existing
adapters, CLI output shapes, delivery ledgers and tests.

## Implemented

### Channel directory (`crates/gateway/src/channel_directory.rs`, `channel_directory/slack.rs`)
- `ChannelEntry`/`ChannelDirectory` with upstream JSON shape (`id`, `name`, `type`, optional
  `thread_id`, `guild`), UTF-8 BOM-tolerant loading, tolerant malformed-entry parsing, and
  `<profile>/channel_directory.json` atomic temp+rename persistence (failed writes keep the
  previous cache).
- Discovery: adapter `Platform::list_channels` hook (Simplex delegates its existing contact/group
  listing, Slack enumerates `users.conversations` per authenticated workspace with cursor
  pagination capped at 20 pages and raw-ID resolution through `conversations.info` + `users.info`
  once per base conversation), session-origin discovery (`sessions.sqlite3` gateway metadata via
  new `hermes_sqlite::list_gateway_session_origins`, fallback `sessions.json`, thread-qualified
  ids/names, skipped for `local`/`api_server`/`webhook`), and `Platform::configured_channels`
  hook (Telegram `extra.dm_topics`/`extra.group_topics` with thread ids and name-clash chat-id
  qualification; added configured entries qualify colliding labels like upstream).
- User-maintained `<profile>/channel_aliases.json` overlay re-applied on every read and build,
  including placeholder entries for aliases whose id has not been discovered yet (`@g.us` → group,
  otherwise dm).
- Resolution helper (`resolve_channel_name_in`): exact case-sensitive id, exact normalized name or
  display label (`#` stripped, case-insensitive), Discord `Guild/channel`, and unambiguous prefix;
  `lookup_channel_type_in`; `format_directory_for_display` with Discord guild grouping/sorted
  channels, DMs last, empty-platform hint and footer. `merge_list_targets` merges directory entries
  into CLI `--list` behind configured home targets (deduped by id).
- Gateway `serve` spawns a 300 s refresh loop over its adapter handles (first refresh at startup).

### Target resolution and plugin seams (`crates/gateway/src/target_syntax.rs`,
`messaging/outbound.rs`, `registry.rs`)
- `PlatformEntry` hooks: `target_parser` / `target_validator` (plain-function builders included)
  and `standalone_sender` (`StandaloneSender` async trait + `StandaloneSendRequest` carrying config,
  profile root, chat/thread, cleaned text, media descriptors, mentions, notify/job id).
- Built-in target syntax parsers wired on registry entries: Slack (channel/thread, user id,
  `<@U...>` mention, `@handle`), Telegram numeric chat/topic, positive-chat named topic and
  `@username`; Discord snowflake chat/thread; Matrix `!room:$event`; Email address; WhatsApp JID;
  Buzz UUID; Signal `group:`; ntfy non-empty.
- `resolve_send_target`: parser first (panic/`Err` → `Target parser failed for platform ...`,
  empty chat → invalid-result diagnostic, `NotExplicit` skips generic rules, validator has final
  say with custom detail), then generic explicit rules (E.164 phone platforms, numeric ids, Matrix
  `!`/`@`, XMPP `@`, `user:`/`user_name:`), then channel-directory resolution; unresolved plugin
  parser errors are strict, `pass_unresolved_references` passes built-in/parser-less-plugin raw refs
  through (cron fallback), with upstream actionable hints.
- `resolve_target_for_send` (home channels + directory-aware target resolution) used by CLI send.
- `send_via_standalone` extracts `MEDIA:`, validates mentions, calls the entry's standalone sender
  and maps result/error/media-dropped/live-home note into `OutboundSendResult`; CLI falls back to
  it when a registered platform entry has a standalone sender and no live adapter.

### Slack username lookup (`crates/gateway/src/slack.rs`)
- `resolve_dm_target` / `resolve_user_id_by_name`: `user_name:@handle`, bare `@handle`,
  `user:U...` and bare `U...`/`W...` resolve to a cached `D...` conversation through paginated
  `users.list` (stable `member.name` only, deleted/bot members ignored, missing/ambiguous handles
  refused with upstream wording) and `conversations.open` (15 s timeout, `im:write` hint on API
  errors). `send` returns the resolution failure instead of posting to a pseudo-id; existing
  `dm_target` callers keep a logged fallback.
- `Platform::list_channels` uses the authenticated workspace tokens, merges session history DMs and
  resolves raw-ID names.

### Outbound reply images and dead-target short-circuiting (`router.rs`, `messaging.rs`,
`dead_targets.rs`, `serve.rs`, `webhook.rs`)
- `extract_images` ports upstream markdown `![alt](url)` and `<img src="...">` extraction with image
  URL marker filtering (`.png/.jpg/.jpeg/.gif/.webp`, fal.media/fal-cdn/replicate.delivery), removes
  only extracted tags (non-image links survive), collapses blank lines and trims. `router::send`
  delivers extracted images through `Platform::send_multiple_images` (with thread metadata) and
  sends residual text through the normal chunked path.
- `DeadTargetRegistry` shared by router, gateway messenger and cron/webhook delivery:
  `record_send_outcome` marks whole-chat `forbidden`/chat-level `not_found` and clears on success.
  Router direct replies, `GatewayMessenger::send_agent_message`, `send_notification` and
  `send_outbound` short-circuit known-dead chats with `target previously confirmed unreachable`;
  `serve::run` attaches the profile registry to both router and messenger (covering webhook
  cross-platform sends and `deliver_only`).

### CLI send / cron skip / session mirroring (`messaging/outbound.rs`,
`crates/cli/src/send_cmd.rs`)
- `maybe_skip_cron_duplicate_send`: matches `HERMES_CRON_AUTO_DELIVER_{PLATFORM,CHAT_ID,THREAD_ID}`
  (thread-aware), returns upstream `success/skipped/reason/target/note` JSON with reason
  `cron_auto_delivery_duplicate_target`; wired into CLI send before adapter/standalone dispatch.
- `mirror_sent_message` + `describe_media_for_mirror`: successful CLI sends append the cleaned text
  or media summary (`[Sent image attachment]`, `[Sent voice message]`, `[Sent N media attachments]`)
  as an assistant-role row to the target chat's active session via `mirror_to_session` and set
  `"mirrored": true` in the JSON result. `OutboundSendResult` JSON adds `mirrored`, `reason`,
  `target` and boolean `skipped`.
- `hermes send --list` merges directory entries + aliases with configured home targets; CLI send
  resolves `#channel`/friendly names through the directory.

## Tests
- `channel_directory`: missing directory, alias placeholders/read/build overlay, resolution table
  (id/name/hashtag/case/guild/prefix/type), display formatting, adapter normalization + persistence,
  session + configured-channel merge/clash qualification, Telegram topic config parsing, SQLite
  gateway-origin discovery, CLI list merge.
- `channel_directory::slack`: pagination/dedupe, session merge with raw-name resolution and
  per-base `conversations.info`/`users.info` dedupe, parser-less team fallback.
- `target_syntax`: all built-in parser forms/normalization.
- `outbound`: image extraction truth table, mirror media summaries and real SQLite session mirror,
  cron duplicate-target skip matrix, plugin parser/validator authority/failures/pass-through,
  built-in parser + directory resolution, standalone sender request/outcome mapping.
- Slack loopback fake API: `users.list` pagination and stable-handle resolution, DM cache,
  missing/ambiguous/deleted/bot-only handle refusal, workspace channel enumeration via
  `list_channels` before/after connect.
- Router tests: markdown/HTML image turn reply delivered via `send_multiple_images` with residual
  text; dead-target reply short-circuit + self-heal.
- Messaging tests: direct messenger dead-target short-circuit, forbidden failure marks dead, clear
  self-heals.
- Webhook loopback: `deliver_only` route short-circuits a registered dead target (non-200, platform
  untouched).
- CLI `send_cli`: directory entry/alias merged into `--list` and `telegram:#alerts` resolves to the
  directory chat/thread; successful send mirrors into a seeded SQLite session and reports
  `mirrored: true`.

## Remaining gaps
- Channel directory: Discord/Telegram live channel enumeration hooks are still minimal (Telegram
  contributes configured topics and session origins only; Discord relies on session origins until
  an adapter guild/channel listing hook is added); plugin platform directory enumeration is not
  loaded from Python plugins; the 300 s refresh loop is process-local and not configurable; load
  tolerates malformed entries but not a corrupt alias file diagnostic (silently empty).
- Target resolution/standalone senders: Rust CLI still has no Python plugin discovery, so plugin
  parsers/validators/standalone senders only apply to entries registered by embedders; standalone
  sender media batching/caption splitting/force-document policy flags beyond the request fields
  are not ported; `hermes send --list` does not format the unfiltered view through
  `format_directory_for_display` (keeps the existing per-platform line renderer).
- Slack user resolution only searches the default/current workspace token (no cross-workspace
  username disambiguation) and ignores `team_setting` for `user_name` API calls beyond the token
  selection; media/approval call paths still fall back to the unresolved pseudo-id on error.
- Router markdown images are extracted on every send path (not only turn replies); streamed reply
  post-stream image rescan and MEDIA + image single-batch merging are not ported.
- Dead-target registry remains process-local hot state with best-effort file persistence; webhook
  `deliver_only` failure still returns generic 502, and error-kind classification remains the
  shared heuristic.
- CLI mirroring does not resolve Slack `user_name`/`user:` targets to DM conversation ids before
  mirroring (mirrors the configured pseudo-target if it is the resolved target), and cron/agent
  `send_message` tool callers beyond CLI are not present in this port beyond messenger helpers.

---

# Platform messaging depth slice 6 (bounded)

Bounded follow-up across per-channel prompts, Discord live config, Matrix catch-up/picker
authority and Slack saved-token metadata; full details, file list and tests live in
`docs/parity/PLATFORM_EXTENSIONS_GAPS.md` ("Platform messaging depth slice 6").

- Cross-platform prompts: `channel_config::resolve_channel_prompt` resolves
  `platforms.<name>.extra.channel_prompts` (exact channel/topic id, then parent chat); Discord,
  Slack, Telegram (topic thread id preferred over parent chat) and Mattermost attach the prompt as
  `MessageEvent.channel_prompt`; the router forwards it in `TurnRequest.channel_prompt` and the
  API-server runner layers it as the turn's ephemeral system prompt (not persisted).
- Discord live config: `LiveConfigWatch` (`live_config.rs`) watches the profile `config.yaml`
  identity and reloads only the platform's merged `extra` through the strict gateway settings
  loader; malformed edits keep the last good snapshot while the same version is retried; Discord
  re-derives channel/mention/bot gates, channel prompts, and interaction user/role allowlists on
  the next event/interaction without reconnect (env precedence preserved, resolved username IDs
  preserved).
- Matrix catch-up: opt-in `catch_up_window_seconds` (0..86400) with atomic per-profile
  `platforms/matrix/store/sync_token.json` checkpoint, saved-cursor `full_state=true` resume,
  window/saved-at/own-join/cap replay selection, startup grace suppression with one-shot summary,
  same-cursor retries with injectable delays/fake clock, rate-limited connect failure keeping the
  cursor, tokenless fallback on rejected cursors, and send-only connect never touching the
  checkpoint. Picker metadata `prompt_authority` binds opener/approvers/chat-scope admins through
  the shared `ApprovalAuthority::check_picker` refusal semantics.
- Slack: saved `slack_tokens.json` metadata (`team_id`, `team_name`, bot id/name) fills sparse
  `auth.test` identity fields during multi-workspace connect; channel prompts resolve for inbound
  messages and slash events.

Remaining gaps: Matrix E2EE/encrypted media/cross-signing, choice-picker reaction redaction on
this base, Discord voice playback and non-Discord live config watches, Slack native voice-note
upload; Telegram rich-message/expensive-model warning/slash-confirm live binding and
email/SMS/webhook gaps remain as documented in the branch-specific parity notes.

---

# Platform messaging depth slice 7 (bounded)

Bounded follow-up closing Telegram intake/picker gaps and adding Matrix E2EE protocol seams while
preserving existing transports, authorization, delivery ledgers and tests. Shared central edits
are narrow (`Platform::attach_slash_confirm_registry` + router registry, `ApprovalAuthority::
check_slash_command`, `MessageEvent`/`MediaAttachment` untouched).

## Implemented

### Telegram live config gates (`crates/gateway/src/telegram/live_config.rs`, `telegram.rs`)
- `TelegramLiveGates` exposes the reloaded platform `extra` snapshot for the upstream
  `_LIVE_GATE_EXTRA_KEYS` (`allow_from`, `group_allow_from`, `allowed_chats`,
  `group_allowed_chats`, `allowed_topics`, `allow_bots`) plus the Rust authz names
  (`allowed_users`, `group_allowed_users`, `allow_all_users`) and intake/channel-prompt keys
  (`free_response_chats`, `free_response_topics`, `ignored_threads`, `require_mention`,
  `mention_patterns`, `bots_require_mention`, `channel_prompts`).
- `LiveConfigWatch` is installed for profile-backed adapters (`with_live_config_watch`, wired from
  `entry()`), refreshed on every intake path (message dispatch, callback authorization, platform
  event authorization, inline queries); a changed `config.yaml` replaces the gate snapshot, keys
  removed by an edit are cleared, malformed edits keep the last good gates (warning once per
  failed version), and an unchanged file costs one stat. Effective authz configs merge the live
  gate keys over the connect-time extra; channel prompts for inbound messages/topics use the live
  snapshot. Env-only fallback behavior is preserved.

### Telegram model picker warning + DM topic seed (`telegram/pickers.rs`, `topics.rs`)
- `ModelWarning` / `ModelWarningCallback` mirror the Discord guard: selecting a model with `mm:`
  invokes the injected callback with `(provider_slug, model_id)`; a warning renders
  `⚠ <title>` + message with a `Switch anyway` (`mc:<index>`) button and Back/Cancel row while
  keeping picker state, acknowledges the tap with `Confirm model selection`, and `mc:` performs
  the switch (recording the existing `model_picker` decision). Without a warning the existing
  immediate switch flow is unchanged.
- `ensure_dm_topic` posts the upstream seed message (`📌 <topic>` in the new `message_thread_id`)
  after `createForumTopic` + persistence; a seed failure is logged and never fails topic creation.

### Live slash-command confirmation registry (`crates/gateway/src/slash_confirm.rs`,
`telegram.rs`, `platform.rs`, `router.rs`, `approval.rs`)
- `SlashConfirmRegistry` ports `approval/slash_confirm.py`: one pending confirm per session
  (newer supersedes), injectable clock/timeout (default 300 s), pop-before-run single execution,
  confirm-id matching, stale invalidation, handler error text
  (`❌ Error handling confirmation: ...`), and authority checking through
  `ApprovalAuthority::check_slash_command` (confirmed command as slash floor, refusal text).
- `GatewayRouter` creates the shared registry and attaches it to every platform
  (`Platform::attach_slash_confirm_registry`); Telegram resolves `sc:<choice>:<confirm_id>`
  callbacks against the registry after the local card claim, sends the handler's non-empty result
  as a follow-up message (inheriting thread metadata), never runs duplicate taps, and leaves both
  the local prompt and registry entry pending on an authority refusal. Without a registry the
  existing local-only behavior and decisions are preserved.

### Matrix E2EE protocol seams (`crates/gateway/src/matrix/e2ee.rs`, `matrix.rs`,
`matrix/catch_up.rs`)
- `e2ee_mode` config (`required`/`optional`/`off`) with upstream aliases and `encryption` /
  `MATRIX_ENCRYPTION` backwards compatibility; `required` refuses connect without a decryptor
  backend, `optional` warns and continues.
- `CryptoStateStore` caches `m.room.encryption` info (seeded from sync state or injected store),
  falls back to an injectable homeserver `EncryptionInfoSource` query (successes cached, failures/
  unencrypted answers not), exposes `is_encrypted` and sorted joined-room `find_shared_rooms`.
- Injectable `MatrixCrypto` trait + encrypted attachment metadata validation (`key` accepts
  `{"k":...}` and `{"key":...}`, `iv`, `hashes.sha256`): outbound media to encrypted rooms
  encrypts through the seam and emits the spec `file: {..., url}` payload (plaintext `info.size`,
  no top-level `url`), failures abort before upload; inbound `m.room.encrypted` timeline events
  decrypt through the seam (preserving event metadata), encrypted media downloads decrypt through
  the seam and cache plaintext, missing metadata/non-MXC URLs/no decryptor produce notices and
  skip caching.
- Warn-once encrypted-drop warnings per room with mode-specific cause (off install hint vs
  configured mode without decryptor); recovery-key cross-signing verification or one-time 0600
  `MATRIX_RECOVERY_KEY_OUTPUT_FILE` bootstrap (never overwritten/logged) invoked at connect when
  E2EE is active; catch-up runtime adds the E2EE decrypted-backlog phase
  (`report_initial_sync_with_e2ee` + once-per-connect `flush_backlog`) wired into `listen`.

## Tests
- Telegram: live `config.yaml` edit refreshes allowlists/channel prompts and clears removed keys,
  malformed edits keep last good state, callback authorization follows live allowlists; model
  picker warning renders confirmation and `mc:` switches; slash-confirm callback runs a live
  registry handler, sends the follow-up, refuses duplicate taps, enforces authority; DM topic
  seed message asserted in the existing topic lifecycle test.
- Slash confirm registry unit tests: register/get/resolve once, superseded ids, expiry/clear,
  handler error text, authority refusal only for matching pending confirms.
- Matrix: mode resolution/aliases/legacy env, required connect refusal, state-store cache/fallback/
  joined rooms, metadata validation, warn-once mode-specific drops, cross-signing
  verify/bootstrap/existing-file/generation failure + 0600 mode, encrypted upload payload and
  failure-before-upload, encrypted upload plaintext-room unchanged, encrypted sync event decryption
  with media decrypt/cache and missing-metadata notice, encrypted drop warning tracking, catch-up
  backlog phase summary.
- Existing Telegram, Matrix, gateway router/approval and workspace tests preserved.

## Remaining gaps
- Matrix: no concrete Olm/Megolm/cross-signing crypto implementation ships in Rust; the bounded
  `MatrixCrypto` seam must be supplied by a host backend (event decrypt, attachment encrypt/
  decrypt, recovery-key verify/bootstrap). Encrypted-room sync only decrypts when that backend is
  attached; delayed decrypt tasks are approximated by the synchronous backlog phase.
- Telegram: rich-message (`sendRichMessage`) formatting/parts/email-detection and desktop
  CJK/details-math guards remain unported; DM topic persistence still uses the profile JSON lane
  store (no config.yaml write-back); live config watching is adapter-local (router-level authz
  settings still load at gateway startup).
- Discord: voice-channel playback/libopus loading, full approval prompt-timeout UI timers and
  model-picker plan metadata remain gaps (model labels/plan line already supported); live config
  watching remains Discord + Telegram only.
- Slack: native Slack voice-note upload remains unported; saved metadata still only fills sparse
  auth identities; Mattermost live config watching is not implemented.
- Email/SMS/webhook gaps remain as documented in `docs/parity/WEBHOOK_EMAIL_SMS_PARITY_NOTES.md`
  ("Remaining gaps") and were not changed in this slice.
