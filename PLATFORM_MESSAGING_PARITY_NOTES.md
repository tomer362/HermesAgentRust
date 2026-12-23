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
  edit/reaction event triggers, document-text inlining, and full live binding of callback
  decisions to gateway approval/clarify waiters (decisions are recorded locally like Discord/Slack).
  Callback authorization does not consult the pairing store (only allowlists/config/env).
- WhatsApp Cloud: group chats (Meta DM-shaped payloads only), templates, document-text inlining,
  voice-note transcoding, full approval/clarify prompt state for interactive button taps (inbound
  taps normalize to their title), retry-after business-use-case header parsing, and shared
  ingress/multiplex profile prefixes.
- Matrix: end-to-end encryption (Olm/Megolm), encrypted media decryption, invite auto-join,
  cross-signing/key verification, approval/model/choice reaction prompts, catch-up replay windows,
  proxies, rich HTML/markdown rendering, room display-name resolution, and preserving named-group
  DM conflict rules.
- Shared media: DNS-pinning against rebinding at connect time, magic-byte validation/transcoding,
  Docker path translation, remote sandbox fetches, and connector download roots.
- Interactivity is still recorded/finalized locally; wiring decisions into live gateway approval,
  clarify and slash-confirm waiters remains a follow-up.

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
