# Discord / Slack platform extensions — scope and remaining gaps

This branch adds a bounded extension to the Rust gateway Discord and Slack adapters while
preserving existing text transport behavior.

## Implemented

- Shared media layer: trusted profile cache writer (`<profile>/cache/{images,audio,videos,documents}`),
  content-addressed deduplication, MIME extension selection, size caps, SSRF validation on initial
  URLs and redirect hops, bounded retries, HTML sign-in rejection, Slack CDN host allowlist, and
  credential stripping on cross-origin generic redirects.
- Media-delivery policy integration: outbound `send_media` validates local paths against
  `MediaPolicy` (credential/system denylist, strict recency, allowlist) before any upload call.
- Discord: multipart attachment uploads, inbound authenticated download/cache, message edits with
  overflow split/preview saturation dedup, draft streaming edits, reactions (+/-, processing
  lifecycle hooks), approval/slash-confirm/clarify components, slash-command and component
  interaction envelopes, user/role/channel authorization helpers, and thread-participation mention
  gating.
- Slack: Block Kit renderer/sanitizer (rich blocks, markdown blocks, feedback buttons, block
  rejection retry), approval/slash-confirm/clarify cards, block-action and slash-request envelopes,
  interactive allowlist authorization, native draft streaming (start/append/stop, cursor strip,
  seal/reopen/fallback), reactions add/remove and lifecycle reactions, inbound file
  download/cache with Slack CDN + SSRF checks, external multipart upload fallback, forwarded
  message projection, and reaction-trigger synthetic events.
- Platform/router lifecycle hooks for processing start/complete (`👀` then `✅`/`❌`).
- Loopback/fake-API tests covering policy denials, streaming edits/drafts, media upload/download,
  interactions/authz, Block Kit, forwarded messages and reaction triggers.

## Depth extension implemented on this branch

### Discord (`crates/gateway/src/discord.rs`, `discord/{recovery,liveness,debounce,forum,allowlist}.rs`, `crates/sqlite/src/discord_recovery.rs`)

- **Missed-message recovery + SQLite ledger**: profile-scoped
  `<profile>/gateway/discord_message_recovery.db` (`discord_messages`, `discord_recovery_scans`,
  `discord_recovery_cursors`, 30-day retention prune) exposed through
  `hermes_sqlite::SqliteDiscordRecovery`. On READY the adapter scans configured/allowed/free-response
  channels (or `*` cached text channels plus cached child threads), respects per-channel cursors
  (a stored cursor narrows but never widens the scan window and is not inherited by threads),
  fetches recent history after the window floor, skips own messages, completed rows, active
  queued/processing claims (10-minute expiry), attempts exhausted at `max_attempts`, and messages
  already answered by a non-down bot reply reference; admitted messages are re-dispatched through
  the live admission gates and capped by `max_dispatches`. Processing start/complete hooks and
  anchored send outcomes mark rows `processing`/`responded` (successful unanchored finals also
  complete rows), advance cursors and persist scan audit counters. Config parsing supports nested
  `missed_message_backfill.*` with env fallbacks, explicit empty `channels: []` disabling scans,
  and clamping (`window_seconds >= 60`, `limit 1..500`, `max_dispatches 1..100`,
  `max_attempts 1..100`).
- **Live history backfill**: `history_backfill` / `history_backfill_limit` fetch recent channel
  history before a mention-gated/thread/reply message (plus reply-anchored context), stop at the
  bot's own message, skip non-conversational status lines, sanitize `[name]` tags, tag
  non-allowlisted senders `[unverified]`, and prepend the `[Recent channel messages]` /
  `[Context around the replied-to message]` block (non-command messages only).
- **Forum posting**: cached forum parent channels (`type == 15`) turn text sends into
  `POST channels/{id}/threads` starter posts with derived `name` (first line, `#` stripped,
  100-char cap) and follow-up chunks posted in the new thread; file media uploads use the
  multipart forum starter with `message.attachments`, returning the starter message id and failing
  when Discord attaches no files.
- **Liveness watchdog**: `websocket_liveness_interval_seconds`,
  `websocket_liveness_failure_threshold`, `websocket_heartbeat_ack_max_age_seconds`,
  `websocket_max_latency_seconds` and `websocket_event_max_silence_seconds` parse strictly
  (non-finite/negative/inexact/bool values disable the knob with 0). The connection tracks
  heartbeat ACKs/latency and DISPATCH stamps; pure `read_websocket_health` / `WatchdogState`
  implement the upstream reason ordering, terminal first-strike reasons and failure threshold,
  forcing a reconnect when unhealthy.
- **Debounce continuations**: bot-authored @mentions open/re-arm a sender-scoped window
  (`text_batch_delay_seconds`/`text_batch_split_delay_seconds`, max window) so unmentioned
  follow-up chunks from the same bot are admitted under `allow_bots: mentions` and mention-gated
  channels; deterministic tests inject the clock.
- **Username-to-ID allowlist resolution**: configured non-numeric allowlist entries resolve
  against guild member account usernames only (`member.user.username`, never nicknames or global
  names), preserving numeric IDs and `*`; resolved IDs replace usernames in the effective
  interaction allowlist snapshot used by slash/component authorization, with prior mappings kept
  across reconnect fetches. Loopback fake-API tests cover `users/@me/guilds` and
  `guilds/{id}/members` pagination fields, wildcard preservation and display-name impostors.

### Slack (`crates/gateway/src/slack.rs`, `slack/{thread_context,model_picker,vault_code,workspaces}.rs`, `platform_lock.rs`)

- **Model picker**: `send_model_picker` renders the provider-stage Block Kit card and stores bounded
  per-workspace picker state; `handle_model_picker_action` authorizes the clicker, enforces the
  optional requester id, drills provider -> model with Back/Cancel, resolves option indexes to
  model/provider IDs, runs the async `ModelSelectedCallback`, updates the message through
  switching/switched/failed states, visibly expires stale controls, and records a `model_picker`
  decision.
- **Vault-code actions**: `send_vault_code_prompt` posts the one-time-code card with an opaque
  token and author/workspace binding; `hermes_vault_code_open` posts an ephemeral refusal to
  non-authors and opens a private modal only for the author; `view_submission` handling validates
  author/workspace/expiry, passes the trimmed code only to the submit callback, retires the card
  without actions and never posts, records or logs the code. Lazy expiry avoids background timers.
- **Thread history hydration/rehydration + root media**: cached `conversations.replies` fetch
  formats `[Thread context — prior messages in this thread ...]` lines with `[thread parent]`,
  `[assistant]` self-bot replies and `[unverified]` non-allowlisted human senders, neutralizes
  untrusted newlines/tag delimiters, applies delta-after-watermark refreshes on active-thread
  mentions, and persists per-thread watermarks in profile `state_meta`
  (`slack_thread_watermark:{team}:{channel}:{thread}`) with a once-per-thread-per-process restart
  rehydration check. Cold-start hydrates recover thread-root image files (including forwarded
  files and `check_file_info` stubs) into the profile media cache and attach them to the event;
  context is prepended only for non-command turns.
- **Multi-workspace config (bounded)**: bot tokens load from comma-separated primary token,
  explicit `bot_tokens`/`tokens` config and `<profile>/slack_tokens.json`; `connect` authenticates
  every token via `auth.test`, stores per-workspace bot identity/token, resolves event team ids
  against authenticated installs (never adopting foreign teams into session scope), uses the
  workspace bot identity for own-message/mention handling, and routes user/channel/thread/outbound
  API calls to the owning workspace token through a bounded channel-team map.
- **App-token lock**: `crates/gateway/src/platform_lock.rs` implements the machine-local scoped
  lock (`HERMES_GATEWAY_LOCK_DIR` or XDG/home state locks) keyed by SHA-256(app token), with
  PID+start-time liveness, live foreign-holder conflict refusal, correction of corrupt records,
  dead-holder reclamation, same-process reacquire and release on disconnect/auth failure. Slack
  acquires `slack-app-token` in `connect`.
- Fake Slack API/Socket Mode tests cover model picker drill-down/cancel/expiry/requester refusal,
  vault-code author checks/modal/submission/retirement/expiry and code non-disclosure, cold-start
  hydration/root image caching, persisted-watermark delta rehydration and no-repeat fetch, app-lock
  release/conflict, and multi-workspace authentication/event routing/outbound token selection.

### Shared media (`crates/gateway/src/media.rs`)

- **Magic-byte validation/transcoding**: image magic sniffing (`sniff_image_mime`), cache gate
  (`looks_like_image`, rejecting HTML/arbitrary bytes and truncated/oversized-box ftyp spoofs),
  audio/AV container sniffing (`sniff_audio_container`, `sniff_audio_extension` correcting cache
  extensions for Ogg/FLAC/MP3/WAV/M4A/AAC/WebM) and bounded BMP/ICO -> PNG transcoding via the
  `image` crate with byte/dimension limits. Image cache writes normalize extensions from magic
  bytes and reject unsupported HEIC/AVIF/TIFF/SVG with an explicit error rather than mislabeling.
- **Connector download roots**: `MediaPolicy::cache_roots` now trusts
  `<home>/downloads/connectors` for the active profile, shared root and every profile directory
  (upstream `CONNECTOR_DOWNLOADS_SUBDIR`), including under strict recency policy.

### Tests

- `crates/sqlite/tests/discord_recovery.rs`: ledger lifecycle, upsert preservation of in-flight and
  completed rows, attempts cap, response cursor advancement, scans and 30-day retention prune.
- Discord unit/loopback tests: config parsing/clamping, injected-clock bot-tag debounce,
  username-only resolution with impostor rejection, forum text/file thread posting and follow-up
  chunks, missed-backfill ledger dispatch/re-scan skip/explicit-empty scan, live history context
  tagging, and liveness watchdog reconnect against a non-ACKing loopback Gateway.
- Slack unit/loopback/fake-API tests: thread hydration/root media, persisted-watermark
  rehydration/delta/no-repeat, model picker, vault code, app-token lock and multi-workspace.
- Media unit tests: magic sniffing, HTML/HEIC cache rejection, BMP transcode, audio extension
  sniffing and connector-root policy trust.

## Remaining gaps (after the follow-up depth slice below)

- Discord: bot-loop guard outer bound beyond the tag window; full approval requester-binding/
  retirement lifecycle beyond the shared gateway approval registry binding
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`); voice-channel playback/libopus loading (voice-message
- Discord: bot-loop guard outer bound beyond the tag window; full approval requester-binding/
  retirement lifecycle beyond the shared gateway approval registry binding
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`); voice-channel playback/libopus loading (voice-message
  upload + ffmpeg transcode seam are ported); Discord model-picker usage-window plan metadata
  beyond `model_labels`/`plan_line` and `approvals.discord_prompt_timeout` UI timers are not ported
  (the shared approval registry timeout still retires cards); expensive-model confirmation now
  ships through the injectable `ModelWarningCallback` seam. The no-thread/free-response
  auto-thread gates (depth slice 5) and the profile `config.yaml` live gate watcher and
  per-channel prompt resolution (depth slice 6 below) are implemented.
- Slack: saved `slack_tokens.json` metadata (`team_id`, `team_name`, bot user/name) fills sparse
  `auth.test` identity fields (depth slice 6); voice clips are classified and cached as audio (no
  separate native Slack voice-note upload API).
- Shared media: HEIC/AVIF/TIFF/SVG transcoding requires an external ffmpeg/rasterizer
  (`rsvg-convert` or `inkscape`) and returns explicit guidance when absent; remote sandbox
  fetches (SSH/Modal/Daytona/Vercel) are not ported.
- Tools vision: HEIC/AVIF/TIFF/SVG are structurally validated and rejected with codec-specific
  conversion guidance (no built-in HEIC/AVIF/TIFF/SVG decoder).
- Slash-confirm decisions remain local-only on every adapter (`docs/parity/GATEWAY_APPROVAL_PARITY.md`);
  approval cards and clarify prompts are bound to live gateway waiters.

---

# Platform messaging and shared-media follow-up depth slice

Bounded follow-up on branch `feat/platform-media-followups` closing the media/platform gaps
above without changing existing transport, authz, streaming or recovery contracts.

## Implemented

### Shared media (`crates/gateway/src/media.rs`, `media/docker.rs`, `media/transcode.rs`, `crates/tools/src/media.rs`, `crates/tools/src/web/safety.rs`, `crates/gateway/src/proxy.rs`)
- **Connect-time DNS pinning**: media downloads build a dedicated reqwest client whose resolver
  validates every DNS answer at connect time (`safety::pinned_client_builder`) and rejects
  metadata/private answers even when the pre-fetch URL check passed (DNS rebinding). Redirects
  stay manual with per-hop validation, the bearer is still stripped on cross-origin generic
  redirects, and platform proxy resolution (`proxy::apply_proxy`) is preserved. The URL pre-check
  and resolver share an injectable lookup seam for deterministic loopback tests.
- **Image validation/transcoding**: bounded ISO-BMFF `ftyp` brand scan (compatible AVIF/AV1 brands
  win over generic HEIF brands; scan bounded by the declared box size), baseline TIFF IFD layout
  validation, and safe-SVG validation (rejects scripts, event handlers, external references,
  DOCTYPE/ENTITY, `foreignObject`, script URLs). Elided/unavailable decoders fail explicitly in
  the cache writer before mislabeling bytes. HEIC/AVIF/TIFF go through bounded ffmpeg `-> PNG`
  transcoding and SVG through `rsvg-convert`/`inkscape`; BMP/ICO keep the pure-Rust PNG path. All
  tools are injectable (`MediaRunner`/`TranscodeTools`) and temp files are cleaned on success and
  failure.
- **ffmpeg audio/voice seam**: shared `transcode_audio_to_ogg_opus` / byte helper using upstream
  voip-tuned libopus arguments, sidecar in-place repair, timeout, failure cleanup and 48 kHz Ogg
  Opus granule duration parsing (`ogg_opus_duration`). Wired into Discord native voice messages
  and Telegram voice uploads.
- **Docker path translation**: `DockerMediaPaths` parses `terminal.*`/`DOCKER` config for
  configured host->container volumes, auto-mounted `/root/.hermes/...` cache/staging mounts,
  persistent per-profile/shared/workspace/legacy-session `/workspace` and `/root` sandbox roots
  and optional mounted host cwd. Longest container-prefix wins; translated files must resolve
  inside the host root; `/root/.hermes` credentials stay untranslated unless explicitly mounted.
  `MediaPolicy::validate` applies translation before allowlist/denylist/recency checks, and the
  existing connector download roots remain trusted.
- **Tools media**: shared image sniffing/validation (`validate_image_data`, `validate_svg`,
  `validate_tiff`) used by both tools and gateway; `vision_analyze` converts inline BMP/ICO to PNG
  and fails HEIC/AVIF/TIFF/SVG early with codec-specific conversion guidance instead of sending a
  provider-rejected media type.

### Discord (`crates/gateway/src/discord.rs`, `discord/recovery.rs`, `discord/interactions.rs`, `platform_lock.rs`)
- **Interaction auth refresh + live callback**: `with_authorization_refresh` reloads the
  allowed-user/role snapshot before slash/component authorization; `with_live_auth` layers the
  host's per-call probe over the snapshot (explicit `Some(false)` revokes even a snapshot-allowed
  user).
- **Reaction cleanup on errors**: pending 👀 reactions are tracked; removal is retried once on
  transient failure, a failed final ✅/❌ cleans up all lifecycle reactions instead of leaving 👀,
  and disconnect cleans any still-open pending reaction.
- **Cross-process bot-token lock**: `platform_lock::DISCORD_BOT_TOKEN_SCOPE` keyed by the bot
  token hash is acquired in `connect` (conflicts refuse before any API call), released on
  disconnect or auth failure, and overridable via `with_lock_dir`.
- **Archived-thread recovery**: missed-message scans discover public archived child threads
  (`GET channels/{id}/threads/archived/public`), cache each thread's metadata before scanning its
  history, and keep per-thread cursors/window floors (bounded to one discovery level).
- **Voice/Opus messages**: `MessageType::Voice` posts Discord's native voice message
  (`flags=8192`, `voice-message.ogg`, real stream duration, waveform) when bytes are already
  Ogg/Opus or transcoded through the injectable ffmpeg seam; otherwise it falls back to a regular
  playable file attachment.

### Slack (`crates/gateway/src/slack.rs`, `slack/audio.rs`, `slack/model_picker.rs`, `slack/tests.rs`)
- **Stream word-boundary edge**: expired-stream reopen backs the resume cut up to the previous
  word boundary; a rejected finalize (`stopStream`/`chat.update` both fail) posts only the unseen
  word-boundary tail as a continuation (or succeeds without duplicate when nothing is unseen),
  never splitting a word or posting a second full copy; oversized tails use the same continuation.
- **Voice clips**: voice-clip detection (`slack_audio` subtype / `audio_message*` name) and
  audio-mime extension resolution ported; mislabeled `video/mp4` clips cache under `cache/audio`
  with a container-matching STT extension (never the old `.ogg` fallback), expose `audio/*` MIME,
  and route as `MessageType::Voice`.
- **Workspace-scoped caches**: processed-timestamp dedup, assistant-thread metadata, last-thread
  and status-start tracking, approval request/resolved keys, clarify resolved keys and model
  picker lookups are all keyed with the workspace marker (the unscoped model-picker legacy key was
  removed), preventing same-timestamp collisions across workspaces.

## Tests
- Media: connect-time DNS rebinding block (injected lookup returns public for pre-check then
  loopback at connect; server accepts zero connections), pinned loopback control preserving Host,
  Docker volume/cache/profile/shared/cwd/legacy translation + traversal/credential guards, AVIF
  compatible-brand bounds, TIFF/SVG validation, fake-runner HEIC/TIFF/SVG transcode and cache
  cleanup, Ogg/Opus duration parsing, voip ffmpeg args and failure cleanup.
- Discord: live-auth/refresh callback allow/revoke for slash and components, reaction retry/final
  failure/disconnect cleanup, token lock conflict/release/auth-failure, archived-thread scan
  normalization, native Ogg/Opus voice message + transcode + fallback file.
- Slack: word-boundary helper/expired reopen/rejected-finalize continuation, mislabeled voice clip
  cache/MIME/routing, workspace-isolated caches; tools media/vision validation and guidance.

---

# Discord interactive prompts and approval/Slack follow-up depth slice

Bounded follow-up closing the remaining prompt/action and approval-card gaps listed above without
changing existing Discord/Slack transports, Block Kit, interactions, media policy or authz.

## Implemented

### Discord (`crates/gateway/src/discord.rs`, `discord/{model_picker,vault_code,interactions,recovery}.rs`)
- **Model picker**: `send_model_picker` posts a provider `string_select` with Cancel and stores
  bounded per-message picker state (`ModelPickerState`); component select/button interactions
  authorize through the existing component gate, enforce an optional requester id (ephemeral
  refusal), drill provider -> partitioned model selects (25 options per select, up to 3 selects /
  75 models so provider tails are not dropped, `model_labels` descriptions and `plan_line` header),
  support Back/Cancel, edit the original interaction response through webhook PATCH after the
  async `ModelSelectedCallback`, visibly expire stale controls, skip blank provider lists, and
  record a `model_picker` decision.
- **Vault-code modal**: `send_vault_code_prompt` posts an opaque-token card; the author-only
  `hermes_vault_code_open` button opens a Discord modal (`MODAL` callback type 9), and modal
  submit (`INTERACTION_CREATE` type 5) validates author/expiry/input, invokes the submit callback
  with the trimmed code only, retires the card with a buttonless notice, refuses forged or late
  submits, and never places the code in callbacks, card edits, logs or decisions.
- **Approval cards**: `approval_mentions` / `DISCORD_APPROVAL_MENTIONS` prepends sorted numeric
  allowlist `<@id>` mentions with an explicit `allowed_mentions.users` list and a bounded mention
  line; shared approval cards render the turn deadline; commands that cannot fit the 2000-char
  cap get an explicit truncation notice and a Deny-only button set (no approval of an unreadable
  command); a resolved click whose interaction edit fails falls back to a message PATCH that
  removes the components and still records the answer.
- **Private archived threads**: missed-message recovery discovers both
  `channels/{id}/threads/archived/public` and `channels/{id}/threads/archived/private` (bounded,
  deduplicated, refused private listing ignored), caching metadata before scanning history.

### Slack (`crates/gateway/src/slack.rs`)
- **Approval refusal + cards**: non-requester approval clicks now receive an ephemeral
  `chat.postEphemeral` refusal (thread-scoped) while the prompt stays pending; shared cards render
  the turn deadline and long commands that exceed the 3000-char section cap become Deny-only with
  a cut notice instead of hiding the tail.
- **Configurable dedup TTL**: `SLACK_DEDUP_TTL_SECONDS` (env-first) or `dedup_ttl_seconds`
  (extra) configures the Socket Mode replay dedup window, bounded to 7 days with invalid values
  falling back to 3600s; `dedup_duplicate_at` exposes an injectable clock for deterministic expiry
  checks.

### Shared approval transport (`crates/gateway/src/approval.rs`)
- Added `format_approval_deadline` and `ApprovalCard::deadline_line` so Discord, Slack and future
  native card adapters render the same "doing nothing means it will NOT run" deadline wording as
  the typed text fallback.

## Tests
- Discord loopback/fake-API: model-picker provider/model partition, requester refusal, Back,
  switching callback + webhook final edit, stale expiry and decision record; vault-code author
  modal, forged/late/expired submit refusal, card retirement and code non-disclosure across all
  recorded API bodies and decisions; approval mentions/deny-only long-command/deadline rendering;
  click-callback failure fallback PATCH + idempotent retirement; private archived thread recovery.
- Slack fake-API/unit: non-requester ephemeral refusal leaving the request pending, long-command
  deny-only card + shared deadline, dedup TTL env/extra precedence and fake-clock expiry/bounds.
- All existing gateway library tests pass unchanged.

---

# Outbound delivery and CLI send depth slice 2

See `docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md` ("Outbound delivery, dead-target suppression
and `hermes send` depth slice 2") for the persistent dead-target registry, silence-narration
suppression, partial split-delivery contract, metadata-aware `send_media_in`, shared outbound
send module and the new `hermes send` CLI command/tests.

---

# Platform interactivity and delivery depth slice 4 (non-Telegram + cross-platform)

Bounded non-Telegram interactivity/delivery slice closing matrix picker, Discord choice-picker
and multi-image/status/progress gaps without changing existing transports, authz, approvals or
tests.

## Implemented

### Matrix reaction pickers (`crates/gateway/src/matrix/picker.rs`, `matrix.rs`)
- `send_model_picker` renders the ten-slot numbered reaction model picker (flat provider/model
  list capped at ten, `model_labels` row chips, provider `plan_line` headers, current model/provider,
  provider/model emoji mapping) and `send_choice_picker` renders the twelve-slot choice picker
  (`/reasoning`, `/fast` with `← current` markers). Both register a bounded prompt keyed by event
  id and seed the bot's reactions.
- Inbound `m.reaction` handling resolves pending pickers inside the prompt room: lazy expiry
  (`with_picker_timeout`, default 300s; model expiry redacts controls and posts the `/model`
  retry notice), allowlist authorization, optional `requester_user_id` binding, invalid-choice
  feedback, single-claim resolution (duplicate taps cannot re-fire), model callback failures
  reported as `Failed to switch model: ...`, choice failures as `Failed to apply selection: ...`,
  positive confirmations posted as replies, and seeded model reactions redacted on resolution.
- Approval reaction prompts now honor `requester_user_id` with `approval_require_sender`
  (default true; extra boolean/string/number override) and refuse other authorized users with
  the non-requester notice; `disconnect` clears pending picker state.

### Discord interactive picker/upload depth (`discord/choice_picker.rs`, `discord/media_batch.rs`,
`discord/model_picker.rs`)
- `send_choice_picker` posts a flat single-select `hermes_choice_select` card (first title line,
  body, Current description, 25-option cap, requester binding, bounded state) and
  `handle_choice_picker_component` authorizes through the existing component gate, refuses
  non-requesters ephemerally, stale-expires missing state with an edit, fires the async callback,
  edits the message with the result/error and records a `choice_picker` decision.
- Model picker optional host warning guard (`with_model_warning` + `ModelWarningCallback` /
  `ModelWarning`): selecting a warned model renders `⚠ **title**` + message with
  `model_expensive_confirm` ("Switch anyway") and `model_expensive_cancel` buttons; confirm
  completes the existing switch flow and records the confirmation `custom_id`, cancel retires
  without switching, expired confirms return the expiry ephemeral notice.
- Native Discord multi-image upload (`Platform::send_multiple_images`): up to ten attachments per
  multipart message (local paths validated/read with upload-size cap, remote URLs fetched through
  the shared SSRF/policy media layer), first caption used, chunk failure falls back to per-image
  `send_media_with`, forum parents keep per-image starter/follow-up semantics.

### Slack delivery/picker depth (`slack/progress.rs`, `slack/image_batch.rs`, `slack.rs`)
- `send_or_update_status` edits one status bubble per `(workspace, channel, thread, status_key)`
  with bounded FIFO cache, falls back to a fresh send when the edit fails, and respects ignored
  channels.
- Native task-card progress (`native_task_cards_enabled` opt-in, `send_native_task_card_progress`,
  `stop_native_task_card_progress`, `native_task_card_destination_supported`): serialized
  per-thread `chat.startStream` (`task_display_mode=plan`, recipient team/user metadata) +
  `chat.appendStream` with `plan_update`/`task_update` chunks (unknown statuses coerce to
  `in_progress`, no `markdown_text` mixing), one fresh-card reopen on
  `message_not_in_streaming_state`, `chat.stopStream` finalization, disconnect cleanup and
  workspace-scoped keys.
- Native multi-image batching: ten images per external-upload batch (`files.getUploadURLExternal`
  per file + one `files.completeUploadExternal` with joined alt comments and thread anchoring),
  refused remote links posted as text, per-image fallback on batch failure.
- `metadata_team_id` now reads the full upstream field set (`scope_id`, `slack_team_id`,
  `team_id`, `team`, `guild_id`, `workspace_id`, nested `source`) so workspace-scoped progress
  and status bubbles match upstream routing.

### Cross-platform + other adapters (`platform.rs`, `matrix.rs`, `email.rs`, `mattermost.rs`, `signal.rs`)
- `Platform::send_multiple_images` default loop delivers each `(location, alt)` through
  `send_media_in` and succeeds when at least one image lands; Mattermost and Signal delegate
  their existing schedulers/batches; Matrix adds `(i/n)` position captions and per-image
  delivery; Email groups local images as one multipart mail and lists URL images as body lines,
  with per-image fallback.

## Tests
- Gateway lib suite (885 tests): Matrix reaction model/choice picker resolution, outsider/
  non-requester/invalid/expired/duplicate refusal and reaction redaction, approval requester
  binding; Discord choice picker refusal/callback/stale expiry/decision, expensive-warning
  confirm/cancel/decision, 12-image Discord batching (10+2 multipart) and empty/missing guards;
  Slack status edit/fallback/ignored-channel, native task cards (start/append/plan+task chunks,
  seal reopen once, stop on disconnect, serialized concurrent updates, workspace isolation),
  11-image Slack batch upload (10+1) and empty/missing guards; Matrix multi-image position
  captions; Email loopback multi-image single multipart message.

## Remaining gaps
- Matrix: Olm/Megolm E2EE, encrypted media, and cross-signing/key verification remain unported.
  Opt-in catch-up replay windows (`catch_up_window_seconds`, persisted sync checkpoint, startup
  grace/exemption replay and rate-limit preservation) and picker opener/approver/admin authority
  fields are implemented in depth slice 6 below; choice-picker reaction redaction matches model
  pickers (depth slice 5).
- Discord: full approval requester-binding beyond shared registry and voice-channel playback
  remain unported. The profile `config.yaml` live gate watcher (channel/mention/bot gates and
  allowlists) and per-channel prompt resolution are implemented in depth slice 6 below; the
  `no_thread_channels`/free-response auto-thread gates ship in depth slice 5.
- Slack: native Slack voice-note upload remains unported; native task-card fallback text remains
  gateway-owned. Saved token metadata beyond token/team identity now feeds sparse `auth.test`
  identity fields (depth slice 6).
- Cross-platform: channel-directory discovery/alias resolution, Slack username/user-target
  resolution, plugin target parser/validator/standalone sender seams, router turn-reply markdown
  image batching, CLI session mirroring, cron duplicate-target skip and direct router/webhook
  dead-target short-circuiting are implemented in the slice documented in
  `docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md` ("Channel directory, target resolution and
  outbound reply delivery depth slice 4"); remaining gaps there cover live Discord/Telegram
  channel enumeration, Python plugin discovery in the Rust CLI and streamed reply image rescan.

---

# Platform messaging depth slice 6: live config, channel prompts, Matrix catch-up and picker authority

Bounded follow-up closing the Discord config watcher/per-channel prompt, Matrix catch-up/picker
authority and Slack saved-token metadata gaps without changing existing transports, authz,
approvals or tests. Shared central edits are narrow (`MessageEvent.channel_prompt` and
`TurnRequest.channel_prompt`).

## Implemented

### Per-channel prompts (`crates/gateway/src/channel_config.rs`, `platform.rs`, `router.rs`, `api_server/mod.rs`)
- `resolve_channel_prompt(extra, channel_id, parent_id)` ports upstream
  `gateway/platforms/base.py`: exact channel/topic id first, then parent chat id; blank or
  non-scalar entries count as absent.
- `MessageEvent` carries an optional `channel_prompt` (`#[serde(default)]`, omitted when `None`),
  resolved by Discord (message and interaction events, thread children inherit parent prompts),
  Slack (message and slash events), Telegram (private topic thread id first, then parent chat id)
  and Mattermost (`channel_id`).
- `TurnRequest.channel_prompt` forwards the resolved prompt to the turn runner; the API server
  runtime layers it as the per-turn ephemeral `ChatTurn.system_prompt` after the persisted profile
  prompt (never persisted into the session prompt), matching upstream's ephemeral prompt behavior.

### Discord live config watcher (`crates/gateway/src/live_config.rs`, `discord.rs`, `discord/live_config.rs`, `discord/allowlist.rs`)
- `LiveConfigWatch` watches `<profile>/config.yaml` file identity (`len` + modification time, plus
  Unix device/inode/ctime) with `load_platform_extra` running the strict `GatewaySettings::load`
  parse (never the env-only fallback): unchanged config costs one stat, a changed file reloads
  one platform's `extra`, malformed/unreadable edits keep the last good snapshot, and the same
  failed version is retried (with the warning emitted once per version) until a good save or
  transient read recovery. `poll_with` is the deterministic injectable seam for tests.
- Discord entry installs the watcher for profile-backed adapters; inbound message admission and
  interaction/slash/component authorization refresh live gates before deciding:
  channel allow/ignore/free-response lists, `require_mention`, `thread_require_mention`,
  `allow_bots`, and the interaction user/role allowlist (`allow_from`/`allowed_users`/
  `allowed_roles`, env-first precedence and operator env values still winning). Previously mapped
  usernames resolve to IDs through the retained username map while raw configured entries stay
  available for later resolution passes; channel prompt lookups use the freshly loaded extra.
  An absent platform block clears extra keys like upstream; approval mention lists follow the live
  allowlist. A failed reload leaves all gates/allowlists at the last good values.
- Per-channel prompt resolution also works through the live extra for Discord messages/interactions
  (threads inherit the parent channel prompt), and tests cover edit/unrelated-edit/failed-edit
  sequences against real `config.yaml` files.

### Matrix opt-in catch-up replay (`crates/gateway/src/matrix/catch_up.rs`, `matrix.rs`)
- `MatrixConfig.catch_up_window_seconds` parses `platforms.matrix.extra.catch_up_window_seconds`
  clamped to `0..86400` (invalid/negative/boolean values disable it).
- `<profile>/platforms/matrix/store/sync_token.json` stores `{user_id, next_batch, saved_at}`
  atomically (temp + rename, 0600 on Unix, BOM/wrong-user/corrupt/invalid rows ignored, temp
  cleaned on write failure). The inbound listener checkpoints `next_batch` before dispatching each
  batch when catch-up is enabled; a disabled window removes a stale checkpoint; send-only
  adapters (`connect` without `listen`) never sync or touch the checkpoint.
- On start with a saved cursor the listener resumes with `since=<token>&full_state=true`, selects
  startup-grace exemptions via `select_catch_up_ids` (window floor bounded by `saved_at - 5s`,
  newest 20 events per room and 100 overall, excludes own-join rooms detected from timeline/state
  membership joins and own-sender events), retries throttles/transient failures on the same cursor
  with injectable delays (`with_catch_up_retry_delays`, default 2/4/8 s; fake clock via
  `with_clock_secs`), fails the connect when a throttle outlasts the retry budget while keeping
  the cursor byte-for-byte, and falls back to a tokenless sync for rejected cursors (4xx except
  429) or non-throttle failures.
- Startup grace drops timestamped events older than `startup_ts - 5s` unless exempted, counts
  skipped events and emits the upstream-style one-shot `Matrix: initial sync skipped ...` summary
  (naming `catch_up_window_seconds` when disabled). Events without timestamps keep existing
  behavior; no new background timers are introduced.

### Matrix picker opener authority (`crates/gateway/src/matrix/picker.rs`, `approval.rs`)
- Picker metadata `prompt_authority` (or `authority`) now binds cards to the opener: `requester_id`
  / `requester_user_id` / `user_id`, optional `requester_name`, `chat_type`, `approvers`
  (wildcard `*`, ids/CSV) and `approvers_only` (ignored for pickers like upstream's empty command
  list). Platform `allow_admin_from` (DM) / `group_allow_admin_from` admins answer any card of
  that chat scope. An absent/empty authority keeps existing behavior, and legacy
  `requester_user_id` binding still returns the picker requester notice.
- `ApprovalAuthority::check_picker` implements the shared refusal (`Only <name> can answer this
  approval.` / admins-only text); refusals leave the prompt pending for its real opener/approver.

### Slack saved-token metadata (`crates/gateway/src/slack/workspaces.rs`, `slack.rs`)
- `slack_tokens.json` entries parse into `SavedSlackToken` (`team_key`, `token`, `team_id`,
  `team_name`, `bot_user_id`/`user_id`, `bot_name`/`user_name`), deduplicated by token and skipped
  when blank. `configured_bot_tokens` keeps its order/dedupe behavior.
- `connect` merges saved metadata into sparse `auth.test` results (team id falls back to the file
  key, team/bot labels/user id fill only missing fields; authenticated values always win), so
  workspaces register identity even when the auth response omits team/user fields.

## Tests
- `channel_config`: exact/parent resolution, blank fallthrough, malformed/null/non-map handling.
- Router: channel prompt propagates to `TurnRequest.channel_prompt` and absent prompts stay `None`.
- Discord: real `config.yaml` live edit refreshes allowed/ignored channels, free-response mention
  gate, open-bot gate, channel prompts (including thread parent inheritance), allowlists and roles;
  malformed edits keep last good state and the next good edit applies; `live_config` unit tests
  cover reload/no-op/malformed retry/injected transient failure/missing platform block.
- Matrix: unit tests for window clamp/checkpoint round-trip/BOM/user guard/cleanup/selection caps/
  own-join/own-sender/grace summaries/rate-limit classification; loopback catch-up replay once
  (window bounds, saved cursor, full_state, checkpoint advance, second start replays none),
  rate-limit cursor preservation + mixed 429/502 retry recovery, rejected cursor tokenless
  fallback, send-only connect checkpoint untouched, picker `prompt_authority` requester refusal,
  admin approval and listed approver resolution.
- Slack: saved-token metadata parse/dedupe/fallback and fake-API sparse `auth.test` workspace
  registration; Slack channel prompt resolution on inbound messages and slash envelopes.
- Telegram: DM/topic prompt resolution and parent-chat inheritance; Mattermost per-channel prompt
  resolution. All existing gateway library tests pass unchanged (1015 total).

## Remaining gaps
- Matrix: bounded Olm/Megolm protocol seams, encrypted media upload/decrypt, cross-signing
  recovery-key handling, encrypted-drop warnings, the catch-up decrypted-backlog phase and
  `e2ee_mode` config are implemented in depth slice 7 below; a concrete built-in Olm/Megolm
  crypto backend remains a host injection (`MatrixCrypto`). Choice-picker reaction redaction
  matches model pickers (depth slice 5); Matrix channel prompts are not wired (upstream Matrix
  does not expose `channel_prompts`).
- Discord: voice-channel playback/libopus loading, full approval prompt-timeout UI timers and
  model-picker plan metadata remain gaps; live config watching is Discord + Telegram only (Slack/
  Mattermost still resolve channel prompts/allowlists from connect-time config; router-level
  message authz remains gateway-startup settings). The `no_thread_channels`/free-response
  auto-thread gates ship in depth slice 5.
- Slack: native Slack voice-note upload is not ported (voice clips still upload as ordinary
  external files and inbound clips cache as audio); saved metadata only fills sparse auth
  identities, no extra workspace routing fields are interpreted.
- Telegram: rich-message (`sendRichMessage`) formatting remains unported (depth slice 7 ports live
  gate refresh, the expensive-model picker confirmation, live slash-confirm callback binding and
  DM topic seed messages).
- Other messaging adapters keep their existing gaps (`docs/parity/PLATFORM_MESSAGING_PARITY_NOTES.md`,
  `docs/parity/WEBHOOK_EMAIL_SMS_PARITY_NOTES.md`).
