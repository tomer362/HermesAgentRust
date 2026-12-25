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

## Remaining gaps

- Discord: history backfill and missed-message recovery, forum posting, voice/Opus,
  username-to-ID allowlist resolution, debounce continuations, gateway liveness watchdog,
  Discord recovery SQLite ledger, and full approval requester-binding/retirement lifecycle beyond
  the shared gateway approval registry binding (`docs/parity/GATEWAY_APPROVAL_PARITY.md`).
  Implemented since: allow-bots modes, opt-in auto-threading/rename, slash-command registry sync
  and proxy controls; the shared router now applies the bot loop guard/chain rules.
- Slack: model-picker and vault-code actions, thread history hydration/rehydration and
  thread-root media, multiple workspaces per adapter, app-token lock, and the stream-finalize
  word-boundary edge case. Implemented since: assistant lifecycle metadata, suggested prompts and
  thread titles, plus proxy controls.
- Shared media: DNS-pinning against rebinding at connect time, magic-byte validation/transcoding,
  voice clips, Docker path translation, remote sandbox fetches and connector download roots.
- Approval and clarify interactions are bound to live gateway waiters
  (`docs/parity/GATEWAY_APPROVAL_PARITY.md`); slash-confirm decisions remain local-only.
