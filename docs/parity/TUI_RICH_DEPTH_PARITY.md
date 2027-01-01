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

### Subagent roster/dock, todo panel and rich chrome

- `crates/tui/src/protocol.rs` parses richer `subagent.list` entries
  (`parent_id`, `depth`, `delegation_id`, `started_at`, `tool_count`,
  `last_tool`, `accepting_steer`, `child_session_id`, `live_transcript`,
  `finished`, `completed_at`, `running_seconds`, `summary`), bounded
  `subagent.tail` results, nested `todo_state`/`todo.updated` snapshots,
  `tool.complete` todo payload fields, `session.usage` ticks and context gauge
  fields (`ContextUsage`), plus clarification revisit-state helpers.
- `crates/tui/src/app.rs` adds `PanelState::Agents` with roster selection,
  transcript tail viewer (bounded loading/available/truncated state, PgUp/PgDn
  scroll, `r` refresh), steer editor (`subagent.steer`), single (`x`) and
  active-all (`X`) interrupt (`subagent.interrupt`), roster refresh (`r`) and
  `/agents [dock|refresh|collapse|expand]`. Request tags send real
  `subagent.list`/`tail`/`steer`/`interrupt` RPCs; responses refresh roster
  state and notice/transcript feedback. The chat dock shows active/total
  counts and up to three bounded rows (`Ctrl+R` collapse) with status glyphs,
  unambiguous short ids, goal, model, tool count, last-tool/detail, elapsed
  time and steer marker. `App::on_tick(now_ms)` drives 1.5 s roster and 5 s
  stats polling deterministically.
- Todo panel renders `Tasks (done/total)` with pending count, nested DFS rows
  (`[x]`/`[>]`/`[ ]`/`[-]`), and `/todo [collapse|expand|status]`; it hydrates
  from `todo_state` on create/resume, `todo.updated`, and `tool.complete`
  payloads. Goal/loop bars render above the composer with titles/prompts and
  `next in …` countdowns from `session.control.update` plus `App::on_tick`;
  the footer adds a context bar/percentage/token gauge (`~` when estimated),
  version, and a deterministic busy spinner/verb/elapsed indicator with an
  activity ring recorded from `status.update`. `/statusbar [full|compact|off]`
  persists the footer mode in `tui-state.json`.
- `crates/rpc/src/server.rs` + `crates/tools/src/todo.rs`: `snapshot_from_history`
  exposes the authoritative todo snapshot derived from stored/live message
  history; `session.create`/`resume` attach `todo_state`; turn completion emits
  `todo.updated` when a snapshot exists and copies bounded context gauge fields
  onto `message.complete`; `session.stats` reports the effective policy
  `context_length` (with `config_context_length` kept as configured).

### Queue editor, paste chips, `$EDITOR` and clipboard fallback

- `crates/tui/src/app.rs`: interactive queue editor (`↑/↓` cycle queued rows
  into the composer with upstream `cycleQueue` direction, `Enter` updates and
  resubmits/sends or keeps the edited row while busy, `Esc` cancels, `Ctrl+X`
  removes), bounded three-row queue window with lead/tail cues and editing
  marker, and persistence commits on edits/removes. Existing `/queue` slash
  commands remain intact.
- `crates/tui/src/paste.rs`: pure chip math ported from upstream
  `pasteExpand.ts`/`pasteStore.ts` (edge preview + `[N lines]` labels,
  collapse thresholds 5 lines / 2000 chars, expand chip under cursor, shift
  span across edits, fold edited span back into a chip, refuse nested chips,
  expand tokens left-to-right with same-label ordering, prune dropped tokens,
  bounded token count/size). `App` handles bracketed paste (`Event::Paste` in
  `main.rs`), `/paste`, `Ctrl+P` expand/collapse when a chip/span is present,
  and expands chips on submit (including slash arguments).
- `crates/tui/src/editor.rs`: `$VISUAL`/`$EDITOR` resolution (shell-tokenized,
  PATH fallback `editor`/`nano`/`pico`/`vi`/`emacs`, `notepad.exe` on Windows,
  `vi` floor), unique temp prompt file with unconditional cleanup, cancel on
  non-zero exit. `Ctrl+G`/`Alt+G`/`/editor` emit `LocalAction::EditText`;
  `main.rs` pauses input, suspends alternate screen/raw mode, runs the editor
  and feeds the result back; unchanged drafts submit the edited text, changed
  drafts queue it locally.
- `crates/tui/src/clipboard.rs`: OSC 52 query/response builders and parser
  (BEL/ST terminators, `c`/`p` selections, invalid payload rejection), tmux/
  screen passthrough wrapping for queries and writes, `HERMES_TUI_FORCE_OSC52`,
  SSH/MOSH remote-shell detection, and a generic native→OSC52 write fallback
  ladder. `main.rs` wires `/copy` to OSC 52 fallback when native tools fail
  (or forced) and `/paste` to native clipboard text or a bounded 500 ms OSC 52
  terminal query on remote sessions; failures render system notices.
- `crates/tui/src/dock.rs`: pure queue-window/agent-id/status-glyph/duration/
  countdown/compact-number/context-bar/activity-spinner helpers shared by the
  renderer and tests.

### Approval paging and clarify card polish

- Approval cards show command metadata (`kind`, `path`, `host`, `risk`)
  alongside the command/tool headers; forward paging is `v`/`PgDn`, backward
  `V`/`PgUp` (`Home`/`End` jump), with `page x/y` in the pager line while
  preserving the 10-line window and existing `tell`/smart-deny/quick-pick/
  history behavior.
- Clarify cards render the full compact batch list (`✓` answered, `▸` active,
  `·` pending) with locked answers and the active question's choices/Other
  row; revisiting a question restores choice cursor, multi-select picks, or
  staged Other text (`clarify_revisit_state`), and a multi-select Other submit
  combines picks + custom text into a JSON array answer string. Progressive
  `clarify.lock` and fallback/expiry/timeout behavior is unchanged.

## Tests

- `crates/tui` unit tests: markdown tables/wrapping/math/tasks/footnotes/diff/
  underline/inline image, LaTeX rewrites, clipboard base64/PowerShell/OSC52/
  validation/platform ladders, state round-trip/corruption/path resolution/
  tilde/atomic nested write.
- `crates/tui/tests/app_tests.rs`: deterministic `App`/`TestBackend` coverage
  for rich transcript rendering, skin/branding and `/skin` config sync,
  statusbar placement/rich chrome/background cards, session picker
  search/mark/bulk archive/unarchive/rename/delete/export/archived/hidden/live
  close/lineage grouping, transcript search/help panels/shortcuts, palette
  ranking/aliases, dynamic catalog/CompleteSlash/CompletePath palette merging,
  the slash.exec→command.dispatch fallback, title/undo/backtrack/compress/
  fork/personality/worktree seams, vault.save_login two-step structured
  answers, dispatch alias/skill/plugin/quick payloads, approval
  paging/tell-then-deny/history/smart-deny copy, progressive clarify
  lock/expiry/fallback/timeout transcripts, recent-session auto-resume, theme
  config sync, goal/loop/subagent footer indicators, subagent
  roster/dock/tail/steer/interrupt actions, todo panel/goal/loop
  bars/context gauge/activity/statusbar modes, interactive queue editing,
  paste-chip expansion and `$EDITOR` effects, and approval metadata/paging
  plus clarify revisit/multi-select polish.
- `crates/tui/tests/loopback.rs`: app-driver picker search/rename/export/
  archive/unarchive/delete against a real loopback `hermes-rpc` fixture server,
  skin/personality config sync and quick-alias/skill dispatch, plus
  catalog/skill/path completion, config-driven recent resume and
  `display.tui_theme` sync, progressive clarify and tell-then-deny approval,
  live subagent roster/tail/steer/interrupt actions, and todo/context
  projection from real RPC events.
- `crates/rpc/tests/session_methods.rs`: stored-session title/history/archive
  and `include_archived` listing round-trip.
- `crates/rpc/tests/tui_completion_config.rs`: bounded `complete.path`
  workspace/context/absolute listings, theme/skin/personality/auto-resume
  config, resolved ready-frame skin payload, hidden session listing,
  `session.undo` prefill, quick/skill command catalog/completion/resolve/
  dispatch and `session.most_recent` round-trips.
- `crates/rpc/tests/todo_projection.rs`: `todo_state` on create/resume,
  `todo.updated` at turn completion, effective context fields on
  `message.complete`, and `session.stats` context parity.

### Gateway skin/branding, rich statusbar chrome and picker depth

- `crates/tui/src/skin.rs` (referenced from `lib.rs`) parses `gateway.ready`
  and `skin.changed` payloads: `#RGB`/`#RRGGBB` tokens, `light_colors`/
  `dark_colors` paired overlays, authored `background` polarity, and branding
  strings (`agent_name`, `welcome`, `response_label`, `prompt_symbol`,
  `help_header`). `Theme::with_skin` maps skin tokens onto the Ratatui palette;
  transcript response labels, composer prompt/welcome chrome and `/help` header
  follow the active branding. `/skin [name]` reads/writes `display.skin`
  through `config.get/set {key:"skin"}`; explicit `/theme` changes reapply the
  skin overlay.
- Footer/statusbar supports `full|compact|off` plus `top|bottom|toggle`
  placement persisted in `tui-state.json` (`status_bar_position`). Full footer
  adds git branch (from `session.info.branch` or a bounded `.git/HEAD` /
  worktree-gitfile reader, no subprocess), connected MCP server count,
  version/update-behind badge, and live-session count; the chat dock renders
  bounded background-session cards from `session.active_list` (polled on the
  same 5 s interval as stats) and `/active` (`/switcher`) opens the picker.
- Session picker parses `hidden`, `parent_session_id`, `_lineage_root_id`,
  live status/model fields. `h` toggles the hidden store
  (`session.list include_hidden`), `H` hides/unhides marked/selected rows via
  `session.set_hidden`, live rows from `session.active_list` are merged and
  `c`/`Ctrl+D` closes them via `session.close` (current-session close starts a
  fresh session), and `g` groups rows parent-before-child with `↳` markers
  when lineage fields are provided.

### Slash command seams, directive dispatch and vault.save_login

- Local `/title [name]` (`session.title`), `/undo [N]` (`session.undo` for one
  turn with prefill/undo_hint, `session.mutate` rewind for N>1), `/backtrack`
  (rewind alias through `slash.exec`), `/compress` argument forms
  (`--preview|--dry-run`, `focus <topic>`, `here [N]`, `--keep N` send
  `session.compress` with the raw arguments in `focus_topic`; bare `/compress`
  keeps its `slash.exec` route), `/fork` (`session.branch` and switch to
  child), `/personality [name|none]` (`config.get/set display.personality`),
  `/worktree` (`slash.exec`), `/skin` and `/active`; `/help` and the keys panel
  use the branding header and list the new commands/aliases. RPC
  `session.undo` now returns `prefill`, `turns_undone` and `intent`;
  `config.get/set` cover `skin` and `personality`; `gateway.ready` carries the
  resolved skin payload from `display.skin` + `<profile>/skins/<name>.yaml`,
  and `config.set skin` broadcasts `skin.changed`.
- `hermes-rpc` `commands.catalog`/`complete.slash`/`command.resolve` include
  configured `quick_commands`; `command.dispatch`/`slash.exec` execute quick
  `alias` and `exec` commands (scrubbed child env, 30 s timeout, redacted
  bounded output) and skill commands (loads the skill body and returns a
  `send` directive with message, display projection and notice). The TUI
  handles `alias` re-dispatch, `skill`/`send` expanded messages with projected
  display text, `plugin`/`exec` output, `prefill` and `notice` directives.
- `vault.save_login` is parsed as a two-step value prompt: identifier (typed
  visibly) then masked password; Enter submits `{"value":"{\"identifier\":…,
  \"password\":…}"}`, while Esc/empty identifier/empty password declines with
  `{"value":""}`. Prompt rendering/title/no-secret masking and footer hint are
  updated.

### Terminal integration, OSC 7501 program status and runtime seams

- `crates/tui/src/terminal.rs`: upstream `TERMINAL_MODE_RESET` sequence (DEC
  locator, passive/SGR/urxvt/UTF-8 mouse modes, focus, bracketed paste,
  alternate screen, kitty keyboard, modifyOtherKeys, attributes, cursor show)
  written at startup and on exit by a `TerminalGuard` that also clears an
  emitted program status; `TerminalDefaults` OSC 10/11 paint slots with
  provenance-based restore (paint only `#RRGGBB`, clear when a later skin drops
  the background, foreground painted only while a paintable background is
  active). `theme::terminal_defaults_for` derives the paint pair from the
  active skin's `background` and text tone (or base ink seeds), applied in the
  main loop whenever the theme/skin changes. Pure Apple Terminal truecolor
  policy helpers (`should_force_truecolor`,
  `should_downgrade_apple_terminal_truecolor`, `plan_truecolor_env`;
  `HERMES_TUI_TRUECOLOR` / `NO_COLOR` / `COLORTERM` / `FORCE_COLOR` aware) and
  `clear_native_frame_sequence` are exposed without mutating process
  environment (crate forbids `unsafe`, Rust 2024 `set_var` unsafe).
- `crates/tui/src/program_status.rs`: OSC 7501 program status protocol
  (`encode_program_status`, `PROGRAM_STATUS_CLEAR`, C0/DEL/C1 stripping,
  whitespace collapse, 2048-byte UTF-8-safe message cap, base64 `msg=`),
  precedence derivation (blocking approval → permission/command, clarify →
  first unanswered question, sudo/secret/vault + `vault.save_login` → auth,
  MCP host cards → question; then busy working; then completion outcome),
  `completion_outcome` rules (interrupted → idle, reply-less error → error with
  reason, partial/previewed error → done), and a debounced/deduplicated
  `ProgramStatusTracker` (150 ms settle, injectable `now_ms`, clear once on
  exit). `App::program_status()` feeds the tracker from the main loop, gated on
  a TTY with `HERMES_TUI_PROGRAM_STATUS=0/false/off/no` opt-out.
- `crates/tui/src/terminal_setup.rs` + `/terminal-setup
  [auto|vscode|cursor|windsurf]`: VS Code/Cursor/Windsurf detection, explicit
  cross-platform config paths (`~/Library/Application Support/...` on macOS,
  `~/.config/...` on Linux, `%APPDATA%` on Windows), JSONC comment/trailing
  comma stripping that preserves string literals, legacy multiline
  `\\\r\n` binding migration to CSI-u sequences, `when`-clause overlap
  conflict detection (global/terminal/non-overlapping/negated contexts),
  backup-before-write, remote SSH refusal and upstream copy. The local slash
  command emits `LocalAction::TerminalSetup`, the main loop executes it off the
  event loop and reports the result/restart hint as a system notice. Startup
  parity hints (IDE setup pending, Apple Terminal, tmux, SSH with upstream
  English copy and ordering) are appended as system lines from `main`.
- `crates/tui/src/runtime.rs`: `ClientRuntime` pure timer seam (`now_ms`-driven
  heartbeat 15 s, immediate-then-750 ms MCP interactive polling) replaces
  wall-clock `Instant` bookkeeping in the main loop; deterministic unit tests
  cover leading/trailing tick timing and backwards clocks.
- `crates/tui/src/emoji.rs`: upstream `ensureEmojiPresentation` (VS16 after
  text-default emoji, explicit VS15/VS16 respected, ZWJ/keycap preservation)
  applied to markdown text before line splitting.
- `crates/tui/src/theme.rs`: `detect_light_mode` now honors
  `HERMES_TUI_BACKGROUND` strict 3/6-digit hex luminance (threshold 0.6),
  treats `COLORFGBG` dark slots 0–15 as authoritative over the allow-list,
  falls through on malformed fields, and supports an injectable allow-list via
  `detect_light_mode_with_defaults`. `terminal_defaults_for` returns the OSC
  11/10 paint pair for a skin/theme.

### Slice 3: OSC color probes, ANSI-256 quantization, activity chrome, save formats and search depth

- `crates/tui/src/terminal.rs`: upstream `parseOscColor` port (`rgb:`/`rgba:`
  1–4 digit channels scaled to 8 bits, `#rgb`/`#rrggbb`/12-digit forms),
  `polarityBackgroundFromForeground` tiebreaker, OSC 10/11 query builders
  (BEL-terminated, tmux/screen passthrough wrapped through
  `clipboard::wrap_osc_sequence`), and a streaming `OscColorProbe` with
  first-writer-wins slots, BEL/ST terminators, interleaved-input tolerance and
  an injectable deadline/timeout. `main.rs` probes both colors once before the
  input thread starts on TTYs with a bounded 150 ms timeout and feeds answers to
  `App::apply_terminal_color_probe`; pure-black background answers are
  distrusted and the foreground supplies the transparent-profile polarity
  tiebreaker. Explicit `HERMES_TUI_LIGHT` / `HERMES_TUI_THEME` pins still win.
- `crates/tui/src/theme.rs`: limited-palette Apple Terminal path
  (`should_normalize_ansi_light_terminal`, `rich_eight_bit_color_number`,
  `normalize_rgb_to_ansi256`, `normalize_for_ansi_light_terminal`):
  xterm-256 cube/gray quantization with the readability ceiling search for
  bright foregrounds and muted bucket 245 for dim roles, applied when
  Terminal.app is in light mode without explicit truecolor/opt-in. Truecolor
  env plans remain pure (the crate forbids `unsafe` process-env mutation).
- `crates/tui/src/dock.rs` + `ui.rs`: busy indicator styles `ascii`
  (100 ms), `emoji` (600 ms), `kaomoji` (upstream English faces, 2500 ms) and
  the preserved `unicode` braille default; `/statusbar indicator
  [ascii|emoji|kaomoji|unicode]` reads/writes `config.get/set indicator`
  (`display.tui_status_indicator`) and persists locally in `tui-state.json`.
  `/statusbar battery [on|off|status]` persists, sends `config.set battery`,
  polls `system.battery` every 30 s through `on_tick`, keeps the last good
  reading across transient RPC errors, and renders the category-coloured
  `⚡/🔋 N%` badge. `App` also tracks the prompt-cache deadline
  (`prompt_cache_warm_until` or stored `prompt_cache.guaranteed/estimated`
  window with rewritten-reason cold handling) rendered as `● live 4m` / `○
  cold`, plus the idle-since-last-response `✓ 4s` clock.
- `crates/tui/src/save.rs` + `app.rs` + `main.rs`: upstream
  `/save [json|md|html] [filename] [redact|--redact]` (default `json`) routes
  through `session.export` and writes the returned content locally on the
  client: named files resolve against the session/launch cwd with `~`
  expansion, default names land under the profile state root's
  `sessions/saved/`, and server filenames are basenamed. New
  `LocalAction::WriteSaveFile` reports upstream `conversation saved to:
  <path>` / `failed to save: <error>` copy. Legacy `/save <path>` markdown
  export and `/export [path]` remain unchanged.
- Transcript search (`app.rs`/`ui.rs`/`protocol.rs`): `tool.start` parses
  `args_text` or serialized `args` into `ToolTrace.args`; search haystacks now
  cover entry text, tool name/args/result detail, and the live streaming turn
  (text, reasoning, tool traces) as a virtual match at `transcript.len()`.
  Jumping to the virtual match scrolls to the live turn; panels preview tool
  args and streaming text.
- Session picker (`app.rs`/`ui.rs`): non-grouped picks use lazy
  `visible_count`/`visible_at` access and `dock::picker_window` so only the
  visible window of very large lists is formatted per frame (5,000-row test),
  while lineage-grouped ordering keeps its existing ordering path.
- `crates/rpc/src/server.rs`: `config.get`/`config.set` cover `indicator`
  (`display.tui_status_indicator`, default `kaomoji`, invalid values refused
  with 4002) and `battery` (`display.battery`, on/off report), backing the
  TUI display-preference sync.

## Remaining gaps (explicitly bounded)

- Full upstream theme/skin pipeline extras still unported: built-in skin color
  derivation engine and i18n catalogs/locale selection; process-env mutation
  for truecolor forcing is impossible without `unsafe` (plans stay pure), while
  live OSC 10/11 probes with timeouts, Apple Terminal ANSI-256 foreground
  quantization, local `tui-state.json` persistence, `display.tui_theme`/
  `display.skin` config sync, resolved profile skin YAML payloads, gateway skin
  colors/branding parsing, OSC 10/11 default color painting and pure truecolor
  policy/plans are implemented.
- Dynamic catalog discovery still lacks plugin command discovery/execution
  server-side, bundles, and retired-alias handling beyond palette hiding;
  quick commands and skill bodies execute through RPC, while plugin command
  dispatch is client-payload compatible only. `/help` reflects local commands
  and branding header, not the full dynamic backend catalog; `hermes-rpc`
  `/compress` is wired through the shared manual-compress core while
  `/worktree` still has no server handler.
- Rich markdown beyond this subset: ANSI color passthrough, footnotes reflow,
  full inline image/kitty/sixel/terminal graphics, file/image attachments,
  clipboard images and startup images (emoji presentation normalization is
  wired).
- OSC 52 clipboard fallback is wired for `/copy` (when native tools fail or
  `HERMES_TUI_FORCE_OSC52=1`) and `/paste` queries OSC 52 with a bounded
  terminal response timeout; JSON/HTML/redact `/save` formats are wired through
  `session.export`, while clipboard-image attachment and startup images remain
  unported.
- Session picker uses lazy windowed access for large non-grouped lists and
  canonical revision-fenced `session.mutate` delete remains unported (picker
  delete still sends `session.delete`); lineage grouping depends on gateway
  fields (`hermes-rpc` still emits `_lineage_root_id: null`/no parent id).
- Approval history is client-local per session (not durable/server-shared),
  long-command paging is a fixed 10-line window, and smart-deny copy is
  explanatory only (the server still computes smart-deny stance).
- Clarify locks are sequential per answer with a single in-flight guard;
  clarify-specific tool trail/result presentation beyond the settled and
  abandoned system lines remains generic, and `timed_out` outcome handling
  relies on request.cancel/tool.complete/message.complete signals.
- Transcript search covers rendered entries, tool args/details and the live
  streaming turn, but help/search panels are viewport-bounded without their own
  scrollbars; inline transcript selection/mouse copy remains unported.
- Server-queued `prompt.cancel` rows and full server-side busy-admission
  destination migration remain unported; queue persistence covers the local
  client queue only.
- CLI entry points were inspected for profile/state conventions; the TUI
  binary gains only `--auto-resume-recent` / `--no-auto-resume-recent` (plus
  `HERMES_TUI_AUTO_RESUME_RECENT`) and the `HERMES_TUI_PROGRAM_STATUS` opt-out;
  `/terminal-setup` writes IDE keybindings from inside the TUI, while startup
  parity hints are appended as system lines rather than an activity overlay.
- Activity chrome now wires kaomoji/emoji/ASCII/braille styles, the battery
  indicator (`system.battery` polled with an injectable RPC backend and
  `display.battery` config sync), prompt-cache live/cold timers and the idle
  clock; server-queued `prompt.cancel` admission rows remain unported. Statusbar
  placement and git/MCP/version chrome and background-session cards are wired.
  Todo updates arrive at turn completion (`todo.updated`) and from
  `session.create`/`resume` snapshots; per-tool live snapshots mid-turn await
  runtime `TurnEvent` enrichment. Subagent polling uses the client ticker
  (1.5 s list / 5 s stats/active) and pure tests call `App::on_tick(now_ms)`
  explicitly. Clipboard image attachments remain unported.

## Verification

CI needs no real terminal: `cargo test -p hermes-tui` runs the deterministic
`App`/`TestBackend` and loopback suites; `crates/tui/tests/terminal_runtime.rs`
covers program status derivation/encoding from App events and prompts,
markdown emoji normalization snapshots, `/terminal-setup` local actions,
`HERMES_TUI_BACKGROUND`/skin terminal-default paint contracts and status
tracker frames; unit tests cover terminal mode reset/OSC 10/11 slots/truecolor
policy plus OSC color parsing/probe streaming/deadline and ANSI-256
quantization, OSC 7501 encoding/control stripping/UTF-8 cap/settling, IDE
keybinding planning/JSONC/conflicts/backups/parity hints, emoji normalization,
`/save` argument/path resolution, battery/prompt-cache parsing and the pure
client runtime timers. `crates/tui/tests/app_tests.rs` adds deterministic
coverage for indicator styles, battery polling/status copy, prompt-cache and
idle timers, `/save` json/html/redact writes, tool-arg/streaming search and
5,000-row picker windowing; `crates/tui/tests/loopback.rs` covers injected
`system.battery`, indicator/battery config round-trips and real
`session.export`-backed `/save` writes. `cargo test -p hermes-rpc --test
session_methods --test method_coverage --test server_requests --test
todo_projection --test subagents --test tui_completion_config` covers the RPC
projections, subagent RPC controls, todo projection and completion/config
methods (including `indicator`/`battery`).
