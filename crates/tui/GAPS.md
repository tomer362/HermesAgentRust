# hermes-tui parity notes and explicit gaps

Upstream sources: `ui-tui/` and `tui_gateway/` at pinned
`403e21026342e4fb5856fee10926213e10b9e678`, plus the local bounded gateway
crate `crates/rpc` (`hermes-rpc`, see its `GAPS.md`).

`hermes-tui` is a bounded but functional Ratatui/Crossterm terminal client.
It attaches over newline-delimited JSON-RPC stdio or WebSocket, renders the
transcript and streaming turn, handles sessions/locally-defined slash commands
and gateway approval/clarify/value prompts where the wire supports them, and
recovers a live session after a disconnect with a bounded reconnect budget.

## What works

- **Attach modes**: `--url ws://...` / `HERMES_TUI_GATEWAY_URL`,
  `--stdio-command "<prog> [args...]"`, `--stdio <prog> [args...]`, and
  `--profile-root <dir> [--fixture <file>]` (in-process `hermes-rpc` server over
  a stdio duplex). Initial `--session <id>` resumes a stored/live session;
  `--title <title>` titles the auto-created session. Startup auto-resume of
  the most recent human-facing session is available through
  `--auto-resume-recent` / `--no-auto-resume-recent` /
  `HERMES_TUI_AUTO_RESUME_RECENT` and the gateway's
  `display.tui_auto_resume_recent` config (`session.most_recent`); `/recent`
  (`/continue`) does it on demand.
- **Transport/RPC client**: newline-delimited stdio and WebSocket frames with
  the 16 MiB frame bound, request/response id correlation, bounded request
  timeout (120 s), background event delivery while requests are pending,
  malformed-frame reporting as `protocol error` without dropping the socket,
  server→client request dispatch and JSON-RPC response frames, and
  `gateway.ping` every 15 s. Uses `hermes-rpc` wire types/envelopes and the same
  method params as the gateway core.
- **Sessions**: startup `session.create` (or resume when `--session` is given),
  `/resume` / `/sessions` → `session.list` picker (`↑/↓`, `1-9`, `Enter`,
  `n` new, `Esc` cancel) with `/` search/filter, `Space`/`Ctrl+A` marking,
  `r` rename, `a`/`u` archive/unarchive, two-press `d` delete, `e` export via
  `session.history`, and `o` archived-row toggle; `/resume <id|prefix>`,
  `/new [title]` / `/clear` (`session.create`; closes the previous live
  session first when it is idle), `/status` (`session.status` text), `/stop` /
  `Ctrl+C` while running (`session.interrupt`). Transcript rehydrates from
  `session.create`/`session.resume` snapshots.
- **Transcript**: user/assistant/system/tool/error rows, converted stored tool
  rows (name, compact args, first-line content preview), wrapped display width,
  bottom-anchored scrolling (`PgUp`/`PgDn`, `Ctrl+Home`/`Ctrl+End`) plus
  focused-entry jump, controls stripped and ANSI escape sequences removed
  before rendering. Assistant markdown renders headings (ATX + setext),
  bullets/task checkboxes/numbered items, blockquotes, horizontal rules,
  footnotes, pipe tables (with wrapping and vertical fallback), images/media
  links, inline math (`$…$`, `\(…\)`) and display math blocks (`$$…$$`,
  `\[…\]`) through bounded LaTeX→Unicode rewriting, inline bold/italic/
  strikethrough/highlight/code/links/autolinks/super/subscript, and fenced code
  blocks with bounded word-aware wrapping and syntax highlighting (rust,
  python, JS/TS, shell, Go, SQL, JSON, YAML, C/C++, Java, TOML, diff);
  plain text is unchanged. `Ctrl+F`/`/search [query]` opens a transcript search
  panel with jump-to-entry, and `/keys` opens a help/keys panel.
- **Themes**: local dark/light palettes plus `/theme [dark|light|auto]` (alias
  `/colors`; `HERMES_TUI_LIGHT` / `HERMES_TUI_THEME` / `COLORFGBG` detection
  for auto). The selected theme is persisted in profile/state
  `tui-state.json` (via `--state-dir`, `--profile-root`, `HERMES_HOME`, …) and
  restored on startup, with explicit env pins taking precedence. On connect
  the client reads `display.tui_theme` through `config.get {key:"theme"}` and
  applies a configured pin unless an explicit env pin owns the theme; `/theme`
  also writes `config.set {key:"theme"}` when the gateway supports it.
  Palette colors drive transcript, tool, prompt, footer, picker and code
  highlighting styles.
- **Queue / steer editing**: `/queue [list|add <text>|edit <N> <text>|remove
  <N>|move <from> <to>|clear|steer <N>]` inspects and edits the local queue;
  `/steer <message>` (and `/queue steer <N>`) sends `session.steer` while a
  turn runs and falls back to local queueing when idle or rejected. The queue
  dock renders a bounded three-row window around the edited row, `↑/↓` cycle
  through queued prompts (upstream `cycleQueue` direction), `Enter` updates and
  sends/resubmits an edited row, `Esc` cancels the edit, and `Ctrl+X` removes
  the edited row. The footer keeps the queued count and transcript notices
  report mutations. Local queues are persisted per session in `tui-state.json`
  across mutations/drains and restored when that session is resumed.
- **Clipboard / export / paste**: `/copy [N|all]` copies an assistant reply (or
  the full markdown transcript) via native platform clipboard commands
  (fallback ladder per OS, PowerShell base64 UTF-8 safe) and falls back to an
  OSC 52 escape sequence (tmux/screen passthrough aware) when native tools
  fail or `HERMES_TUI_FORCE_OSC52=1` is set. `/paste` reads native clipboard
  text (or queries OSC 52 with a bounded terminal response timeout on remote
  shell sessions) and inserts it at the cursor; large multi-line pastes
  collapse into `[[ … [N lines] … ]]` chips on bracketed paste or `/paste`,
  `Ctrl+P` expands/collapses the chip under the cursor (or opens the slash
  palette when no chip is present), edits inside an expanded span stay
  attached, and submission expands every chip in order. `/editor` and
  `Ctrl+G`/`Alt+G` edit the draft in `$VISUAL`/`$EDITOR` (shell-tokenized;
  PATH fallback `editor`/`nano`/`pico`/`vi`/`emacs`, `notepad.exe` on Windows)
  and submit the edited prompt or queue it if the draft changed meanwhile.
  `/export [path]` (alias `/save`) writes a markdown transcript atomically with
  parent directories created and `~` expansion to the given path or the
  session cwd/default filename. Picker `e` exports stored session history to
  markdown. Side effects run from the runtime effect loop and report
  success/failure as a system notice.
- **Model picker panel**: `/models` or bare `/model` requests `model.options`
  and opens a bounded overlay; `↑/↓`/`j/k` select, `Enter` sends `config.set`
  `{key:"model", value:"<model> --provider <slug>"}` for the live session, and
  `Esc` closes. `/model <args>` still falls through to `slash.exec`.
- **Streaming**: `message.start`, `message.delta`, `tool.start`, `tool.complete`
  (running/complete/blocked status), `message.complete` (complete/interrupted/
  error, usage totals, recoverable suffix), per-session `seq` deduplication and
  filtering to the focused session, `session.events.since` replay after
  reconnect. Tool lines render live beside the streaming assistant and move
  into the completed assistant entry.
- **Composer**: multi-line input (`Shift+Enter`, `Alt+Enter`, `Ctrl+J`, or a
  trailing `\` + `Enter`), char-boundary cursor editing (`←/→`, word moves with
  `Ctrl`, `Home/End`, `Ctrl+A/E`, `Backspace/Delete`, `Ctrl+W/U/K`), input
  history (`↑/↓` when no palette and no queue edit), collapsed paste chips with
  `Ctrl+P` expansion (bracketed paste and `/paste`), `Ctrl+G`/`Alt+G`
  `$EDITOR`, `Ctrl+C` interrupt → clear draft → exit, `Ctrl+D` exit, `Ctrl+L`
  new session, `Ctrl+F` search, `Ctrl+O` models, `Ctrl+X` sessions (or remove
  a queued row while editing), `Ctrl+P` paste chip or slash palette,
  `Ctrl+R` agents dock collapse/expand, `Ctrl+Home/End` transcript
  top/bottom.
- **Busy behavior**: plain input submitted while a turn is running queues
  locally (footer count); the next prompt drains automatically after
  `message.complete`. A server `4009 session busy` reply also queues locally.
- **Slash palette**: local `/` completion (`Tab`, `Shift+Tab`, `↑/↓`, `Enter`
  applies a non-exact prefix; footer hints) for `/help`, `/keys` (`/hotkeys`),
  `/search` (`/find`), `/new` (`/clear`, `/reset`), `/resume` (`/sessions`),
  `/recent` (`/continue`), `/status`, `/stop` (`/interrupt`), `/queue` (`/q`),
  `/steer` (`/s`), `/models`, `/theme` (`/colors`), `/copy`, `/paste`,
  `/editor`, `/agents` (`/subagents`), `/todo` (`/tasks`), `/statusbar`,
  `/export` (`/save`), `/quit` (`/exit`). Matching ranks exact name/alias, name/alias
  prefix, name/alias substring, description substring and fuzzy subsequence
  matches, shows aliases in palette rows and help. `commands.catalog` merges
  non-shadowed backend commands and skills (with canon aliases, retired names
  hidden, `slash_exec: false` hidden); `complete.slash` supplies command,
  argument and inline `/skill` completions; `complete.path` supplies trailing
  path / `@file:` / `@folder:` / `@` directive completions with upstream
  replacement semantics. Unknown slash commands fall through to `slash.exec`
  (with a `command.dispatch` retry for upstream's not-mine refusal);
  `!cmd` falls through to `shell.exec`; unsupported methods surface the
  gateway's `-32601` gap as an error line.
- **Prompts (server→client requests)**: `approval` (choices from explicit
  `choices` / `allow_permanent` / `allow_session` / `smart_denied`, `↑/↓`,
  `1-N`, `o/s/a/d`/`t` quick keys, `Enter`, `Esc`/`Ctrl+C` deny), 10-line
  command paging with `v`/`PgDn` forward and `V`/`PgUp` backward (page x/y
  indicator), kind/path/host/risk metadata rows alongside the command,
  "No, and tell Hermes…" steer-then-deny flow (steer failure/rejection keeps
  the instruction queued, then denies), smart-deny explanatory copy, and a
  bounded per-session decision history via `/approvals history`; `clarify`
  (compact batch list with `✓`/`▸`/`·` markers and locked answers, numbered
  choices, free-text "Other", multi-select via Space and typed Other combined
  into a JSON-array answer string, prefilled reconnect `answers`, Tab/Shift+Tab
  question switching that restores the choice/multi/Other cursor state, `Esc`
  cancel-all) sends progressive `clarify.lock` calls when
  `canonical_clarify_batch` is advertised (single final response fallback),
  renders settled/abandoned transcript lines and handles expired/timeout
  outcomes; `sudo`, `secret`, `vault.unlock_prompt`, `vault.code` (masked
  where appropriate, `Enter` submits `{value}`, `Esc`/`Ctrl+C` sends empty
  value). `request.cancel` removes the card. Unsupported request methods are
  declined immediately with `-32601` using upstream's unknown-method text.
  `client.capabilities` is sent on every connection with `server_requests:
  true` and client identity.
- **Reconnect/resume recovery**: on disconnect the client preserves the live
  transcript, streaming text/tools, `last_seq` and session target, schedules
  reconnects with a 3-attempts-per-60s sliding budget (delays 100/250/500 ms),
  re-runs `client.capabilities`, resumes the session, keeps local live state
  and replays `session.events.since` after `last_seq` when the turn is still
  running; replaces the transcript from the authoritative resume snapshot when
  the turn finished offline; falls back to a fresh session if a reconnected
  gateway answers `4007`/`4001`; and finalizes a partial turn as an error when
  the recovery budget is exhausted. `open_requests` from
  `session.resume`/`session.events.since` are re-delivered to the prompt
  handler, deduplicated by request id.
- **Status/footer and rich chrome**: connection state
  (connecting/connected/reconnecting n/3/disconnected), session title or short
  id, model/provider/version, activity spinner/verb with elapsed time while a
  turn runs, context gauge (`[bar] pct · used/max`, `~` estimated marker, fed by
  `session.stats`, `message.complete` context fields and `session.usage`
  events), queued count, token total, notice/hints, modal
  prompt/picker/panel controls, `/statusbar [full|compact|off]` persisted in
  `tui-state.json`, goal/loop indicators and one-row goal/loop bars with live
  countdowns/titles/prompts hydrated from `session.control.read` and
  `session.control.update`, `status.update` activity ring/transcript lines,
  task checklist panel (`Tasks (done/total)` with nested DFS items and
  `[x]`/`[>]`/`[ ]`/`[-]` glyphs, hydrated from `session.create`/`resume`
  `todo_state`, `todo.updated`, and `tool.complete` todo snapshots, toggled by
  `/todo`), subagent dock (`Ctrl+R` collapse, bounded rows with status glyph,
  short id, goal, model, tools, elapsed, detail, steer marker), `/agents`
  roster overlay with transcript tail, steer editor, single/all interrupt,
  and refresh actions, and periodic `subagent.list`/`session.stats` polling via
  the client ticker. The session picker shows pinned/archived markers from
  richer `session.list` rows.

## Unported upstream UI features

- Ink renderer internals: React reconciler, `Static` viewport, render caches,
  mouse hit-testing/selection/copy, hyperlinks, focus graph, resize coalescing,
  and terminal-keyboard setup (bracketed-paste input and OSC 52 clipboard
  copy/paste fallback are wired).
- Full theming/skin pipeline (gateway `gateway.ready` skin colors/branding,
  OSC 10/11 probes, truecolor forcing), i18n catalogs and locale selection.
  `display.tui_theme` config sync and local `tui-state.json` persistence are
  both wired; gateway skin colors/branding remain unported.
- Advanced markdown/terminal media beyond the bounded subset: ANSI color
  passthrough, emoji presentation normalization, inline images/kitty/sixel/
  terminal graphics, file/image attachments, clipboard images, startup images;
  transcript search covers rendered entries only and panels are not scrollable.
- Full slash ecosystem: quick/plugin/bundle commands and skill execution
  beyond palette listing, skills/plugins hubs, reasoning/fast controls,
  `/billing` / credits / subscription / free-tier overlays, connectors and
  vault management overlays, onboarding/setup wizard, `/compress`, `/branch`,
  `/undo`/`/rewind`/backtrack, `/title`, `/worktree`, `/personality`,
  voice/wake/pet/battery/usage overlays, debug overlays. Dynamic
  `commands.catalog` + `complete.slash` + `complete.path` palette entries and
  argument/path/inline-skill completion are wired; `/help` remains the static
  local table. The local `/models` picker covers only the flat
  `model.options` -> `config.set model` path.
- Agent activity charms/kaomoji faces (the bounded ASCII/braille spinner +
  rotating verbs and goal/loop bars are wired), prompt-cache timers, rich
  status rule extras (battery, git branch, MCP count, version/update badge),
  statusbar top/bottom placement (modes are full/compact/off), server-queued
  `prompt.cancel` rows, inline `{!cmd}` shell interpolation, `!cmd` execution
  (client sends `shell.exec`, unported in `hermes-rpc`),
  destructive-command confirmations for slash commands, active-session
  switcher/background session cards, usage tick notifications, protocol-error
  gateway diagnostics beyond the notice, hidden-store toggle and
  compression-lineage grouping in the picker. Live todo updates are emitted at
  turn completion (`todo.updated`), not per tool call mid-turn.
- Approval extras still absent: server-side approval queue coalescing, `/approve
  all` queue handling, durable decision history (client history is local per
  session), and non-command approval kinds beyond the gateway payload. Command
  metadata rows and forward/back page keys (`v`/`V`/`PgDn`/`PgUp`) are wired.
- Clarify extras still absent: clarify-specific tool-complete/result trail
  presentation beyond settled/abandoned system lines, canonical shared-control
  one-card-per-question flow, and non-sequential parallel locks (the client
  allows one in-flight lock at a time). Batch question status list, revisit
  restore and multi-select Other answers are wired.
- Prompt extras: `vault.save_login` (requires structured JSON answer) is
  declined `-32601`; desktop/window/preview/terminal/tour/theme/connection/
  setup server requests are declined `-32601`; secret/sudo batch variants and
  prompt bell/sound are absent.
- Session picker extras: live-session close/activation, hidden-store toggle,
  compression-lineage grouping, preview wrapping, large-list virtualization
  beyond the rendered window (1-9 quick pick and rendered window scroll are
  bounded), and canonical revision-fenced `session.mutate` delete.
- Clipboard/export extras: clipboard-image attachment (`clipboard.paste`
  server RPC and image tokens), JSON/HTML `/save` formats and redaction flags.
  OSC 52 copy fallback and `/paste` text clipboard (including OSC 52 query)
  are wired.

## Behavioral simplifications and deviations

- **Reconnect is transport attach, not gateway respawn**: the client reconnects
  to the configured endpoint. For `--profile-root` the same in-process
  `RpcServer` is reused (live sessions survive); for `--url` the listener is
  expected to keep session authority; for `--stdio-command` /
  `--stdio` reconnect spawns a fresh child process, so a new gateway process
  will usually answer `4007`/`4001` and the client starts a fresh session.
  Upstream's shared gateway owner bootstrap, single-use ticket auth, gateway
  ensure/respawn and crash-loop owner state are not ported.
- **Recovery budget** mirrors upstream's 3 attempts per 60 s sliding window
  only when a session id is known (`plan_gateway_recovery`). A failed initial
  connection with no session does not retry. Reconnect delay is a short fixed
  backoff (100/250/500 ms) rather than upstream's launcher timing.
- **Running-session resume**: if a turn is still running and this client still
  holds its local streaming state, it preserves local state and replays events
  after `last_seq`. If the client attaches fresh to an already-running session
  (or local streaming state was lost), the resume snapshot has no inflight
  assistant text (see `hermes-rpc` gaps: `inflight`/`queued` are null), so the
  prior partial deltas are not reconstructed; subsequent deltas stream into a
  new placeholder. When the turn finished offline, the resume snapshot is
  authoritative and old ring events are not replayed into it.
- **Focused session only**: events for other live sessions are ignored by the
  single view. Prompts for another session stay queued in memory and appear
  when that session becomes active; there is no persistent background-session
  card or multi-view ownership. Switching sessions clears transient picker
  state, and a fresh resume replaces the transcript without keeping a
  background subscription to the prior session.
- **`/new`** leaves a running previous session live in the gateway (no
  `session.close`), while an idle previous session is closed before the create
  request. The client does not re-attach prompts/turns for the abandoned live
  session until it is explicitly resumed.
- **Local queue**: queued messages are client-side, editable/reorderable via
  `/queue` and the interactive queue editor (`↑/↓` cycle, `Enter` update/send,
  `Esc` cancel, `Ctrl+X` remove), persisted per session in `tui-state.json` and
  restored on resume; they are sent one at a time after `message.complete`.
  `session.steer` is best-effort (rejected/ended turns requeue locally);
  upstream's full pending input destination migration and busy-admission
  redirect semantics are not ported. Queue navigation intentionally follows
  upstream's `cycleQueue` direction (`↑` advances toward later rows, `↓`
  wraps backward), so `↓` after the first row wraps to the last.
- **Slash commands** remain a local subset plus dynamic catalog/complete
  entries. The palette ranks command names/aliases by exact/prefix/substring/
  fuzzy match and descriptions by substring; `/re` can still match both
  `resume` and alias `reset`. Argument/path completions are live via
  `complete.slash`/`complete.path`; skill command bodies and plugin/quick
  commands are not executable by `hermes-rpc` yet. `/status` shows only the
  bounded `session.status` output from `hermes-rpc`, not upstream's full
  rendered status/billing/context dashboard.
- **Theme persistence** uses local `tui-state.json` (`--state-dir` /
  `--profile-root` / `HERMES_HOME` / `~/.hermes`) and syncs with `config.yaml`
  `display.tui_theme` when the gateway exposes `config.get/set theme`;
  explicit `HERMES_TUI_THEME` / `HERMES_TUI_LIGHT` env pins outrank both the
  persisted pin and config sync.
- **Input rendering** clips long single-line drafts horizontally (no horizontal
  scroll), shows at most five composer rows, and has no selection/copy. Cursor
  position is placed for the visible composer line.
- **Prompt rendering** is text-first and viewport-bounded (prompt panel max 22
  rows; approval commands page 10 wrapped lines at a time with `v`/`PgDn` and
  backward with `V`/`PgUp`). Long clarify question/answer text is
  clipped/wrapped within the panel; batch questions render as a compact list
  with locked answers beside the active question.
- **Status indicators**: dedicated goal/loop bars and todo/agents/queue docks
  sit above the composer within a bounded height; the footer carries compact
  spans plus the context gauge/activity spinner. The status bar supports
  full/compact/off locally; top/bottom placement and upstream kaomoji/battery/
  git/MCP chrome remain unported. Subagent polling runs on the 250 ms ticker
  (1.5 s list interval, 5 s stats interval) and is suspendable in pure tests
  via explicit `on_tick(now_ms)` calls.

## Protocol gaps inherited from / interacting with `hermes-rpc`

- `hermes-rpc` now emits real `approval`/`clarify` server requests from profile
  turns (and exposes the sudo/secret/vault value-prompt transport), re-delivers
  `open_requests` on resume/replay, and emits `request.cancel` on
  timeout/interrupt/close/disconnect. It advertises only that subset in
  `client.capabilities`; desktop window/preview/tour/theme requests remain
  unsupported and are declined `-32601`.
- Fallthrough/remaining unported methods (`shell.exec`, voice/connector/
  billing/etc.) answer `-32601`; the client shows those errors rather than
  hiding them. `hermes-rpc` supports `commands.catalog`, `complete.slash`,
  bounded `complete.path`, `slash.exec`/`command.dispatch`, `session.most_recent`,
  `clarify.lock`, and a bounded `config.get`/`config.set`
  (model/reasoning/busy/theme/auto_resume_recent) plus `session.branch`/fork/
  mutate. The TUI uses the catalog/completion/config/control endpoints
  directly; local `/theme`, `/approvals`, `/goal`, `/loop`, `/cron` etc. still
  route through `slash.exec`.
- `session.resume` snapshots now carry `pending_approval`, `open_requests` and
  a history-derived `todo_state`, but still omit `inflight`, `queued` and
  auto-continue state; `session.create` rejects seed messages and branching;
  busy `prompt.submit` returns `4009`; `tool.start`/`tool.complete` carry only
  call id/name (no call args, result previews, durations or per-tool todo
  snapshots; blocked results can carry `{blocked:true}`) while turn-completion
  emits `todo.updated` and `message.complete` carries context gauge fields;
  `gateway.ready` carries an empty skin and `change_events: true` (groups.changed only); WebSocket
  has no auth ticket/subprotocol negotiation and no
  `connection.request`/hosted-room/canonical transport surface.
- `session.status` returns the bounded text summary only; tool/skill/model
  inventories in `session.info` are empty/partial projections. `session.list`
  accepts `include_archived` and projects `pinned`/`archived`; `session.title`
  and `session.history` now resolve stored (non-live) sessions as well as live
  ones, while canonical lineage/cursor/pin fields remain absent.
- `request.cancel` and replay `open_requests` are now produced by `hermes-rpc`
  and parsed by the client; the client sends progressive `clarify.lock` calls
  when the gateway advertises `canonical_clarify_batch` and falls back to one
  final response otherwise. `complete.path` is a bounded local filesystem
  listing (no git/fuzzy workspace walk, plugin `@` providers, or remote
  backend listings); `commands.catalog` now includes skill pairs but skill
  bodies still are not executable by `hermes-rpc`.

## Verification

CI needs no real terminal: `crates/tui/tests/app_tests.rs` drives the pure
`App` state machine and renders through Ratatui `TestBackend` (markdown
tables/math/images/diff, theme/queue persistence and recovery, picker
search/bulk/rename/archive/delete/export, transcript search/help panels and
shortcuts, clipboard/export effects, palette ranking and the model picker,
dynamic catalog/completion palette + dispatch fallback, approval
paging/metadata/tell/history/smart-deny, progressive clarify lock/timeout
transcripts, recent auto-resume, theme config sync, subagent roster/tail/steer/
interrupt panel and dock actions, todo panel/goal/loop bars/context gauge/
activity spinner/statusbar modes, interactive queue editor, paste chips and
`$EDITOR` effects, and clarify revisit/multi-select Other); new unit tests in
`crates/tui/src/{dock,editor,paste,clipboard}.rs` cover deterministic
formatting/window/editor resolution/paste span math and OSC 52 parsing/fallback
ladder. `crates/tui/tests/loopback.rs` exercises the real client loop and app
driver against `hermes-rpc` servers over stdio duplex and WebSocket loopback,
including streaming text/tool events, session list/new/resume, catalog/path
completion, config-driven recent resume/theme sync, progressive clarify and
tell-then-deny approval, picker search/rename/export/archive/delete,
server→client request responses, protocol noise, disconnect erroring,
replay-based reconnect recovery, subagent roster/tail/steer/interrupt actions
against a live registry; and todo/context projection.
`crates/rpc/tests/tui_completion_config.rs` covers bounded `complete.path`,
theme/auto-resume config and `session.most_recent`;
`crates/rpc/tests/todo_projection.rs` covers history-derived `todo_state`,
`todo.updated`, effective context fields and `session.stats` parity. See
`docs/parity/TUI_RICH_DEPTH_PARITY.md` for the rich-depth parity details.
