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
