# TUI Rich Depth Parity Notes

Upstream baseline: `403e21026342e4fb5856fee10926213e10b9e678` (read-only checkout at
`/Users/rachelbernadsky/tmp/hermes-agent-upstream`). Upstream sources inspected:
`ui-tui/src/components/markdown.tsx`, `ui-tui/src/components/streamingMarkdown.tsx`,
`ui-tui/src/lib/mathUnicode.ts`, `ui-tui/src/lib/syntax.ts`,
`ui-tui/src/lib/clipboard.ts`, `ui-tui/src/lib/osc52.ts`,
`ui-tui/src/lib/themeBoot.ts`, `ui-tui/src/lib/pendingInputs.ts`,
`ui-tui/src/lib/sessionExport.ts`, `ui-tui/src/components/activeSessionSwitcher.tsx`,
`ui-tui/src/components/queuedMessages.tsx`, `ui-tui/src/components/overlay.tsx`,
`ui-tui/src/app/queueSlash.ts`, `ui-tui/src/app/slashCatalog.ts`,
`ui-tui/src/app/slash/registry.ts`, `ui-tui/src/content/hotkeys.ts`, `ui-tui/src/hooks/useCompletion.ts`,
`ui-tui/src/app/slashOffer.ts`, `ui-tui/src/lib/slashCatalog.ts` (via
`ui-tui/src/app/slashCatalog.ts`), `ui-tui/src/components/prompts.tsx`,
`ui-tui/src/app/useApprovalAnswers.ts`, `ui-tui/src/app/goalStatus.ts`,
`ui-tui/src/app/loopStatus.ts`, `ui-tui/src/app/clarifyTranscript.ts`,
`ui-tui/src/app/useConfigSync.ts`, `ui-tui/src/app/useMainApp.ts`,
`ui-tui/src/components/todoPanel.tsx`, `ui-tui/src/app/sessionResumeView.ts`,
`ui-tui/src/__tests__/{markdown,mathUnicode,themeBoot,contentTables,canonicalSessionPicker,clipboard,approvalPromptPaging,approvalTell,approvalAction,clarifyTranscript,slashCatalog,useCompletion,inlineSlashSkill}.test.*`,
plus the local `crates/tui`, `crates/rpc` and `crates/cli` sources.

This slice is a bounded extension of `hermes-tui`. Existing TUI/RPC/CLI behavior
is preserved; no `unsafe` is used, no vendor dependencies were added, and
`PORT_SPEC` was not edited.

## Implemented

### Rich markdown (`crates/tui/src/markdown.rs`, `crates/tui/src/math.rs`)

- **Tables**: GFM pipe tables (header + divider, optional alignment colons,
  escaped pipes), proportional column sizing, word-wrapped cells with inline
  markdown/emphasis retained, header/separator accents, and a vertical
  `header: value` fallback for narrow or very tall tables.
- **Math**: bounded LaTeX → Unicode rewriting (`\alpha`, operators, set/logic
  symbols, arrows, `\mathbb`/`\mathcal`/`\mathfrak`, accents, balanced
  `\frac`, scripts, sizing/style wrappers, `\pmod`/`\tag`, `\boxed` highlight
  sentinels). Inline `$x$` / `\(x\)` (with currency-prose guards) and display
  `$$…$$` / `\[…\]` blocks (single- and multi-line, unclosed fallback to prose).
- **Images/media**: inline `![alt](url)` renders `[image: alt] url`, whole-line
  `MEDIA:` targets (optionally quoted/backticked) render as media links, and
  `<summary>`/HTML details shells are handled.
- **Richer blocks/inline**: setext headings, task checkboxes (`☑`/`☐`),
  footnote definitions/refs, highlight `==x==`, superscript/subscript,
  autolinks (`<https://…>`, `<mailto:…>`, email), bare URLs with trailing
  punctuation separated, nested emphasis, and dunder-safe underscores.
- **Wrapping/highlighting**: word-aware span wrapping with hard-break fallback,
  markdown-in-markdown fences, diff line coloring, and additional language
  specs (C/C++, Java, TOML/INI, HTML/XML, Markdown) alongside the existing
  rust/python/JS/TS/shell/Go/SQL/JSON/YAML set.

### Persistent theme and queue state (`crates/tui/src/state.rs`, `crates/tui/src/theme.rs`)

- One versioned `tui-state.json` document per profile/state root storing the
  theme pin and per-session queued prompts. Atomic writes with parent-dir
  creation, 0600 state permissions, tolerant reads of missing/corrupt files,
  and cross-platform path resolution (`--state-dir` / `--profile-root` /
  `HERMES_TUI_STATE_DIR` / `HERMES_HOME` / `HERMES_RUST_HOME` / `~/.hermes`,
  with `HOME`, `USERPROFILE`, or `HOMEDRIVE`+`HOMEPATH`).
- `/theme [dark|light|auto]` (alias `/colors`) persists the pin and restores it
  on startup; explicit `HERMES_TUI_LIGHT` / `HERMES_TUI_THEME` shell pins
  outrank persisted state. App state emits `LocalAction::SaveState` effects
  only when a state dir is configured, preserving pure in-memory `App` tests.
- Queued prompts persist on every local mutation/steer/drain and are restored
  when a stored session is created/resumed (including unbound-queue handoff),
  with a transcript notice and footer count.

### Session picker actions (`crates/tui/src/app.rs`, `crates/tui/src/ui.rs`, `crates/rpc/src/server.rs`)

- Session list picker now supports search/filter (`/` then typing), quick-pick
  and navigation over filtered rows, per-row marking via `Space` and
  `Ctrl+A` mark-all-visible, bulk archive (`a`) / unarchive (`u`), two-press
  delete (`d d`), rename editor (`r`, `session.title`), markdown export
  (`e`, `session.history` → local `WriteFile`), and archived-row toggle (`o`,
  `session.list {include_archived: true}`). Rows render `★` pinned and
  `(archived)` markers plus marked/search/status headers.
- RPC additions: `session.list` accepts `include_archived` and projects
  `pinned`/`archived`; `session.title` read/rename and `session.history` work
  for stored (non-live) sessions as well as live ones; existing live-session
  behavior and error codes are preserved.

### Transcript search, panels and jumps

- `Ctrl+F` or `/search [query]` (alias `/find`) opens a transcript search
  panel listing matching entries with selection/typing/backspace; `Enter`
  jumps and focuses the matched entry (viewport follows `focused_entry`),
  while `PgUp`/`PgDn` and new output clear the focus. `Ctrl+Home`/`Ctrl+End`
  jump to transcript top/bottom.
- `/keys` (alias `/hotkeys`) opens a viewport-bounded help/keys panel.
- Keyboard additions: `Ctrl+F` search, `Ctrl+O` model picker, `Ctrl+X` session
  picker, `Ctrl+P` opens the slash palette, alongside existing shortcuts.

### Slash palette, dynamic catalog and completions

- Added `/search` (`/find`), `/keys` (`/hotkeys`), `/theme` alias `/colors`,
  `/recent` (`/continue`); palette ranking now covers exact name/alias,
  name/alias prefix, name/alias substring, description substring, and fuzzy
  subsequence matches with stable ordering.
- `crates/tui/src/catalog.rs` parses `commands.catalog` (pairs, canon aliases,
  `slash_exec`, categories, skills, retired names, warning) and merges
  non-shadowed backend commands and skills into the palette; local commands
  keep precedence and retired or `slash_exec: false` entries are hidden.
- `complete.slash` routes command-name, argument, and inline `/skill`
  completions (the latter filtered to `kind: "skill"`), while `complete.path`
  covers trailing path tokens and `@`/`@file:`/`@folder:` references, using
  upstream's replacement semantics (leading slash dedupe, response
  `replace_from`, stale-response dropping). The RPC side adds bounded
  `complete.path` local filesystem listing (session/client cwd, `~`, `./`,
  absolute paths, `@` directives, max 30 items); `commands.catalog` now lists
  skill pairs as upstream does.
- Unknown slash commands still fall through to `slash.exec`; `/snapshot
  restore`-style refusals that name `command.dispatch` retry through
  `command.dispatch`, and local `/approvals history` / `/theme` / `/recent`
  keep their specific behavior while other arguments reach the gateway.

### Approval extras (paging, steer-then-deny, history, smart deny)

- Long approval commands wrap and page 10 lines at a time with `v`; the
  panel shows `lines N–M of T` paging hints before choices.
- Every approval with Deny adds the local "No, and tell Hermes what to do
  instead" row (number/row selection or `t`), types an instruction, and
  `session.steer`s it into the running turn before answering `deny`. A
  refused/failed steer keeps the instruction in the local queue, then denies.
  Esc backs out of instruction entry without answering.
- Approval decisions are recorded in a bounded per-session history surfaced
  by `/approvals history`; `smart_denied` prompts show explanatory copy and
  only render the gateway's once/deny choices (no "Always allow").

### Clarify progressive locks and timeout transcripts

- When `client.capabilities` advertises `canonical_clarify_batch: true`, each
  batch answer is sent through `clarify.lock` and the card stays up until
  `remaining` is empty (or `expired`); older gateways that answer `-32601`
  fall back to the single final `{answers, outcome}` response. Cancels,
  expired/timeout `request.cancel` events and abandoned forms flushed at
  `tool.complete`/`message.complete` render the `question → answer` summary
  or abandoned-form system line (`(timed out)`, `(cancelled)`, `(expired)`).

### Recent-session resume, theme config sync and status indicators

- `session.most_recent` drives opt-in startup auto-resume: `AppOptions`
  supports explicit on/off or config-driven (`display.tui_auto_resume_recent`
  via `config.get {key: "auto_resume_recent"}`), the CLI adds
  `--auto-resume-recent` / `HERMES_TUI_AUTO_RESUME_RECENT`, and `/recent`
  resumes the latest human-facing stored session on demand.
- `config.get/set {key: "theme"}` read/write `display.tui_theme`; the TUI
  hydrates that pin at connect (explicit env pins still outrank it) and
  `/theme` syncs back to `config.yaml` when the gateway supports it while
  preserving the local `tui-state.json` cache.
- `session.control.read` and `session.control.update` hydrate footer
  goal/loop indicators (turns/subgoals/gates, parked/paused reasons, loop
  cadence/runs), and `subagent.list` hydrates `active/total agents`.
  `status.update` notices land in the transcript. The todo panel remains
  absent because `tool.complete`/runtime `TurnEvent` carries no todo wire
  fields in this port.

### Clipboard / export

- Clipboard helpers now include base64-encoded PowerShell UTF-8 writes and
  reads, platform read ladders (`pbpaste`, PowerShell base64, `wl-paste`,
  `xclip`, `xsel`), clipboard sanity validation, and OSC 52 sequence builders
  (with tmux/screen passthrough wrappers).
- `/export` expands a leading `~`, creates missing parent directories, and
  writes atomically via the shared state writer; picker exports reuse the same
  markdown transcript serializer and local write path.

## Tests

- `crates/tui` unit tests: markdown tables/wrapping/math/tasks/footnotes/diff/
  underline/inline image, LaTeX rewrites, clipboard base64/PowerShell/OSC52/
  validation/platform ladders, state round-trip/corruption/path resolution/
  tilde/atomic nested write.
- `crates/tui/tests/app_tests.rs`: deterministic `App`/`TestBackend` coverage
  for rich transcript rendering, theme/queue persistence and queue recovery,
  picker search/mark/bulk archive/unarchive/rename/delete/export/archived
  toggle, transcript search/help panels/shortcuts, palette ranking/aliases,
  dynamic catalog/CompleteSlash/CompletePath palette merging, the
  slash.exec→command.dispatch fallback, approval paging/tell-then-deny/history/
  smart-deny copy, progressive clarify lock/expiry/fallback/timeout
  transcripts, recent-session auto-resume, theme config sync, and goal/loop/
  subagent footer indicators.
- `crates/tui/tests/loopback.rs`: app-driver picker search/rename/export/
  archive/unarchive/delete against a real loopback `hermes-rpc` fixture server,
  plus catalog/skill/path completion, config-driven recent resume and
  `display.tui_theme` sync, progressive clarify and tell-then-deny approval.
- `crates/rpc/tests/session_methods.rs`: stored-session title/history/archive
  and `include_archived` listing round-trip.
- `crates/rpc/tests/tui_completion_config.rs`: bounded `complete.path`
  workspace/context/absolute listings and theme/auto-resume config plus
  `session.most_recent` round-trips.

## Remaining gaps (explicitly bounded)

- Full upstream theme/skin pipeline remains unported: gateway skin colors,
  OSC 10/11 terminal probes, truecolor forcing, and i18n catalogs (the local
  `tui-state.json` pin plus `display.tui_theme` config sync are implemented).
- Dynamic catalog discovery still lacks quick commands, plugin commands,
  bundles, retired-alias handling and project-local skill execution beyond
  listing (skill bodies still need gateway/CLI support); the `/help` panel
  remains the static local command table.
- Rich markdown beyond this subset: ANSI color passthrough, emoji presentation
  normalization, footnotes reflow, full inline image/kitty/sixel/terminal
  graphics, file/image attachments, clipboard images and startup images.
- OSC 52 clipboard helpers are implemented/tested but not wired as a runtime
  fallback when native clipboard tools fail; `/paste` and clipboard-image
  attachment are still absent; `/save` JSON/HTML/redact formats are unported.
- Session picker does not switch among background live sessions/close live
  rows, show compression lineage, virtualize very large lists beyond the
  rendered window, or toggle hidden-session storage (`session.set_hidden`).
- Approval history is client-local per session (not durable/server-shared),
  long-command paging is a fixed 10-line window, and smart-deny copy is
  explanatory only (the server still computes smart-deny stance).
- Clarify locks are sequential per answer with a single in-flight guard;
  clarify-specific tool trail/result presentation beyond the settled and
  abandoned system lines remains generic, and `timed_out` outcome handling
  relies on request.cancel/tool.complete/message.complete signals.
- Transcript search scans rendered transcript text only (not tool args or
  streaming deltas) and help/search panels are viewport-bounded without their
  own scrollbars; inline transcript selection/mouse copy remains unported.
- Interactive queue editor keys/panel (`queuedMessages` window/editing cursor),
  input-history editor, and server-queued `prompt.cancel` rows remain unported;
  queue persistence covers the local client queue only.
- CLI entry points were inspected for profile/state conventions; the TUI
  binary gains only `--auto-resume-recent` / `--no-auto-resume-recent` (plus
  `HERMES_TUI_AUTO_RESUME_RECENT`) for the recent-session resume toggle.
- Goal/loop indicators are footer-only (no countdown timer tick or dedicated
  bars), and subagent indicators are hydrated at session create/resume rather
  than polling `subagent.list` after every turn; the todo panel awaits wire
  fields from `tool.complete`/runtime events.

## Verification

CI needs no real terminal: `cargo test -p hermes-tui` runs the deterministic
`App`/`TestBackend` and loopback suites; `cargo test -p hermes-rpc --test
session_methods --test method_coverage --test server_requests --test
tui_completion_config` covers the RPC projections and new completion/config
methods.
