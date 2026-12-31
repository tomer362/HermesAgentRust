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
- **Themes / skins / branding**: local dark/light palettes plus
  `/theme [dark|light|auto]` (alias `/colors`; `HERMES_TUI_LIGHT` /
  `HERMES_TUI_THEME` / `HERMES_TUI_BACKGROUND` / `COLORFGBG` detection for
  auto), persisted in
  `tui-state.json` and synced with `display.tui_theme` through `config.get/set`.
  `gateway.ready` and `skin.changed` skin payloads apply hex color tokens
  (`crates/tui/src/skin.rs`, including `light_colors`/`dark_colors` paired
  overlays and authored `background` polarity) plus branding strings
  (transcript response label, composer prompt symbol, welcome line, help
  header) and `/skin [name]` reads/writes `display.skin` through
  `config.get/set {key:"skin"}`. Palette colors drive transcript, tool, prompt,
  footer, picker and code highlighting styles. Skins that author a `#RRGGBB`
  background paint the terminal's OSC 11/10 defaults (foreground tracks the
  skin/base text tone) and restore them on exit, alongside the full terminal
  mode reset sequence (`crates/tui/src/terminal.rs`).
- **Terminal status / IDE setup / hints**: OSC 7501 program status frames
  report working, blocked (approval/clarify/auth/question with the blocking
  prompt), done, error (reason) or idle states with a 150 ms settle to the
  terminal, and clear on exit (`crates/tui/src/program_status.rs`, opt out with
  `HERMES_TUI_PROGRAM_STATUS=0`). `/terminal-setup [auto|vscode|cursor|windsurf]`
  detects VS Code/Cursor/Windsurf terminals, migrates legacy multiline
  keybindings to CSI-u, refuses conflicting `when` contexts, backs up existing
  `keybindings.json` and writes the cross-platform config path
  (`crates/tui/src/terminal_setup.rs`). Startup parity hints cover pending IDE
  setup, Apple Terminal, tmux and SSH sessions with upstream English copy.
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
  `/active` (`/switcher`), `/recent` (`/continue`), `/status`, `/stop`
  (`/interrupt`), `/queue` (`/q`), `/steer` (`/s`), `/models`, `/theme`
  (`/colors`), `/skin`, `/personality`, `/copy`, `/paste`, `/editor`,
  `/agents` (`/subagents`), `/todo` (`/tasks`), `/statusbar` (`/sb`),
  `/export` (`/save`), `/worktree`, `/quit` (`/exit`). `/help` renders the
  active branding help header (default `Local commands`) and reflects new
  commands/aliases. `/title [name]` and `/undo [N]` (plus `/backtrack`) use
  `session.title`/`session.undo`/`session.mutate rewind` directly; `/fork`
  branches through `session.branch` and switches to the child; `/compress` with
  `--preview|--dry-run`, `focus <topic>`, `here [N]` or `--keep N` sends a
  `session.compress` request with the raw arguments in `focus_topic` (the
  shared runtime manual-compress parser handles the flags/forms; bare
  `/compress` and `/compact` keep the existing `slash.exec` path);
  `/personality [name|none]` syncs `display.personality` through
  `config.get/set`; `/worktree` delegates to `slash.exec`; `/skin` syncs
  `display.skin`. `commands.catalog` merges non-shadowed backend
  commands, quick commands and skills; `complete.slash` supplies command,
  argument, quick-command and inline `/skill` completions; `complete.path`
  supplies trailing path / `@file:` / `@folder:` / `@` directive completions.
  Unknown slash commands fall through to `slash.exec` (with a
  `command.dispatch` retry for upstream's not-mine refusal) and handle
  `exec`/`plugin` output, `alias` re-dispatch, `skill`/`send` message display
  plus submit, `prefill` and `notice` directives; quick and skill command
  bodies are executable by `hermes-rpc`. `!cmd` falls through to `shell.exec`;
  unsupported methods surface the gateway's `-32601` gap as an error line.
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
  value) and `vault.save_login` (two-step identifier then masked password,
  answering `{"value":"{\"identifier\":...,\"password\":...}"}` and declining
  empty/Esc). `request.cancel` removes the card. Unsupported request methods are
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
  id, model/provider/version with update-behind badge, git branch (from
  `session.info.branch` or a bounded `.git/HEAD`/gitfile lookup), connected
  MCP-server count, activity spinner/verb with elapsed time while a turn runs,
  context gauge (`[bar] pct · used/max`, `~` estimated marker, fed by
  `session.stats`, `message.complete` context fields and `session.usage`
  events), queued count, token total, notice/hints, modal
  prompt/picker/panel controls, `/statusbar [full|compact|off|top|bottom|toggle]`
  persisted in `tui-state.json` with top/bottom footer placement, goal/loop
  indicators and one-row goal/loop bars with live countdowns/titles/prompts
  hydrated from `session.control.read` and `session.control.update`,
  `status.update` activity ring/transcript lines, task checklist panel
  (`Tasks (done/total)` with nested DFS items and `[x]`/`[>]`/`[ ]`/`[-]`
  glyphs, hydrated from `session.create`/`resume` `todo_state`,
  `todo.updated`, and `tool.complete` todo snapshots, toggled by `/todo`),
  subagent dock (`Ctrl+R` collapse, bounded rows with status glyph, short id,
  goal, model, tools, elapsed, detail, steer marker), `/agents` roster overlay
  with transcript tail, steer editor, single/all interrupt, and refresh
  actions, periodic `subagent.list`/`session.stats`/`session.active_list`
  polling via the client ticker, and background-session cards with a live
  count. The session picker shows pinned/archived/hidden/live markers, filters
  by text, toggles hidden (`h`) and archived (`o`) stores, hides/unhides rows
  (`H` → `session.set_hidden`), closes live rows (`c`/`Ctrl+D` →
  `session.close`), and groups lineage rows (`g` when the gateway supplies
  `parent_session_id`/`_lineage_root_id`).

## Unported upstream UI features

- Ink renderer internals: React reconciler, `Static` viewport, render caches,
  mouse hit-testing/selection/copy, hyperlinks, focus graph, resize coalescing,
  and terminal-keyboard setup (bracketed-paste input and OSC 52 clipboard
  copy/paste fallback are wired).
- Full theming pipeline extras still unported: process-env truecolor forcing
  (impossible without `unsafe`; pure plans remain), built-in skin derivation
  engine, user skin YAML engine, and i18n catalogs/locale selection. Live OSC
  10/11 probes with bounded timeouts and foreground polarity tiebreak, Apple
  Terminal ANSI-256 foreground quantization, gateway skin colors/branding
  parsing, paired light/dark overlays, OSC 10/11 default painting with
  restore-on-exit, pure truecolor policy/plans, local `tui-state.json`
  persistence and `display.tui_theme`/`display.skin` config sync are wired.
- Advanced markdown/terminal media beyond the bounded subset: ANSI color
  passthrough, inline images/kitty/sixel/
  terminal graphics, file/image attachments, clipboard images, startup images;
  panels are not scrollable. Emoji presentation normalization (VS16 after
  text-default emoji) is wired; transcript search covers rendered entries,
  tool args/details and streaming deltas.
- Full slash ecosystem: plugin command discovery/execution (client handles
  `plugin` dispatch payloads, but `hermes-rpc` has no plugin-command backend),
  bundles, skills/plugins hubs, reasoning/fast controls, `/billing` / credits /
  subscription / free-tier overlays, connectors and vault management overlays,
  onboarding/setup wizard, voice/wake/pet/battery/usage overlays, debug
  overlays. Quick commands and skill commands are catalogued and executable
  through `hermes-rpc` `command.dispatch`/`slash.exec`; `/compress` preview/
  focus/here forms use the ported `session.compress` manual-compress backend
  (`hermes_runtime::manual_compress`); `/worktree` delegates to `slash.exec`
  (no `hermes-rpc` handler). `/branch` and `/rewind` keep their `slash.exec`
  path alongside `/fork`'s direct `session.branch` seam. `/help` reflects local
  commands and branding headers; the local `/models` picker covers only the
  flat `model.options` -> `config.set model` path.
- Remaining activity/command chrome: server-queued `prompt.cancel` rows and
  admission destinations, inline `{!cmd}` shell interpolation, `!cmd` execution
  (client sends `shell.exec`, unported in `hermes-rpc`), destructive-command
  confirmations for slash commands, full active-session switcher controls
  beyond the picker live rows/background cards, usage tick notifications,
  protocol-error diagnostics beyond the notice, and RPC-side
  compression-lineage/parent projection in `session.list` (client grouping
  works when rows carry `parent_session_id`/`_lineage_root_id`). Live todo
  updates are emitted at turn completion (`todo.updated`), not per tool call
  mid-turn. Kaomoji/emoji/ASCII/braille indicator styles, `/statusbar
  indicator`, battery polling (`system.battery`) with `/statusbar battery`,
  prompt-cache live/cold timers and the idle-since-response clock are wired;
  goal/loop bars, todo/agents/queue docks and background-session cards remain
  wired.
- Approval extras still absent: server-side approval queue coalescing, `/approve
  all` queue handling, durable decision history (client history is local per
  session), and non-command approval kinds beyond the gateway payload. Command
  metadata rows and forward/back page keys (`v`/`V`/`PgDn`/`PgUp`) are wired.
- Clarify extras still absent: clarify-specific tool-complete/result trail
  presentation beyond settled/abandoned system lines, canonical shared-control
  one-card-per-question flow, and non-sequential parallel locks (the client
  allows one in-flight lock at a time). Batch question status list, revisit
  restore and multi-select Other answers are wired.
- Prompt extras: desktop/window/preview/terminal/tour/theme/connection/setup
  server requests are declined `-32601`; secret/sudo batch variants and prompt
  bell/sound are absent. `vault.save_login` is answered with the structured
  JSON string expected by the backend.
- Session picker extras still unported: canonical revision-fenced
  `session.mutate` delete (picker delete still sends `session.delete`), and
  server-side compression lineage projection (the client can group rows when
  fields are present, while `hermes-rpc` still emits `_lineage_root_id: null`).
  Large non-grouped lists use lazy windowed access and a bounded
  `picker_window`; 1-9 quick pick, rendered window scroll, live-row closing,
  hidden store toggle/hide RPC, archived toggle and bulk actions are wired.
- Clipboard/export extras: clipboard-image attachment (`clipboard.paste`
  server RPC and image tokens) and startup images remain unported; JSON/HTML
  `/save` formats with `[filename]` and `[redact]` now route through
  `session.export` and write locally (legacy `/save <path>` markdown and
  `/export` remain). OSC 52 copy fallback and `/paste` text clipboard
  (including OSC 52 query) are wired.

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
  `complete.slash`/`complete.path`; quick and skill command bodies execute
  through `hermes-rpc`, while plugin command discovery/execution remains
  unported server-side (the client renders `plugin` dispatch payloads). Bare
  `/compress`, `/branch` and `/rewind` retain the existing `slash.exec` route;
  `/compress` preview/focus/here forms use `session.compress`, `/fork` uses
  `session.branch`, `/title` uses `session.title`, `/undo` uses `session.undo`
  (or `session.mutate` rewind for N>1), `/personality` uses `config.get/set`,
  and `/worktree` forwards to `slash.exec`. `/status` shows only the bounded
  `session.status` output from `hermes-rpc`, not upstream's full rendered
  status/billing/context dashboard.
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
  spans plus the context gauge/activity indicator and supports full/compact/off
  modes with top/bottom placement, git branch, connected MCP count, update
  badge, style-aware busy indicator (kaomoji/emoji/ascii/unicode, default
  retained as unicode to keep the original port output stable), optional
  battery badge, prompt-cache live/cold timer and idle-since-response clock.
  Subagent polling runs on the 250 ms ticker (1.5 s list interval, 5 s
  stats/active-session interval) and is suspendable in pure tests via explicit
  `on_tick(now_ms)` calls.
- **Save formats**: `/save [json|md|html] [filename] [redact|--redact]` calls
  `session.export`, resolves the local destination against the session cwd or
  profile state root (`sessions/saved/`), and writes atomically; a non-format
  argument keeps the legacy `/save <path>` markdown export. `tui-state.json`
  also persists indicator/battery display preferences alongside theme, queues
  and statusbar mode/placement.

## Protocol gaps inherited from / interacting with `hermes-rpc`

- `hermes-rpc` now emits real `approval`/`clarify` server requests from profile
  turns (and exposes the sudo/secret/vault value-prompt transport), re-delivers
  `open_requests` on resume/replay, and emits `request.cancel` on
  timeout/interrupt/close/disconnect. It advertises only that subset in
  `client.capabilities`; desktop window/preview/tour/theme requests remain
  unsupported and are declined `-32601`.
- Fallthrough/remaining unported methods (`shell.exec`, voice/connector/
  billing/etc.) answer `-32601`; the client shows those errors rather than
  hiding them. `hermes-rpc` supports `commands.catalog` (built-ins + quick
  commands + skills), `complete.slash`, bounded `complete.path`,
  `slash.exec`/`command.dispatch` (quick alias/exec and skill invocation
  directives), `session.compress`, `session.most_recent`, `clarify.lock`, and
  a bounded `config.get`/`config.set` (model/reasoning/busy/theme/skin/
  personality/auto_resume_recent) plus `session.branch`/fork/mutate. The TUI
  uses the catalog/completion/config/control endpoints directly; local
  `/theme`, `/approvals`, `/goal`, `/loop`, `/cron`, `/worktree` etc. still
  route through `slash.exec`.
- `session.resume` snapshots now carry `pending_approval`, `open_requests` and
  a history-derived `todo_state`, but still omit `inflight`, `queued` and
  auto-continue state; `session.create` rejects seed messages and branching;
  busy `prompt.submit` returns `4009`; `tool.start`/`tool.complete` carry only
  call id/name (no call args, result previews, durations or per-tool todo
  snapshots; blocked results can carry `{blocked:true}`) while turn-completion
  emits `todo.updated` and `message.complete` carries context gauge fields;
  `gateway.ready` carries the resolved skin payload from `display.skin` plus
  optional `<profile>/skins/<name>.yaml` fields and `change_events: true`
  (no built-in color derivation engine; the TUI consumes the supplied colors/
  branding); WebSocket has no auth ticket/subprotocol negotiation and no
  `connection.request`/hosted-room/canonical transport surface.
- `session.status` returns the bounded text summary only; tool/skill/model
  inventories in `session.info` are empty/partial projections. `session.list`
  accepts `include_archived`/`include_hidden` and projects
  `pinned`/`archived`/`hidden`; `session.title`/`session.undo` and
  `session.history` now resolve stored (non-live) sessions as well as live
  ones, `session.undo` returns the backed-up prefill, while canonical
  lineage/cursor/pin fields remain absent (`_lineage_root_id` is null).
- `request.cancel` and replay `open_requests` are now produced by `hermes-rpc`
  and parsed by the client; the client sends progressive `clarify.lock` calls
  when the gateway advertises `canonical_clarify_batch` and falls back to one
  final response otherwise. `complete.path` is a bounded local filesystem
  listing (no git/fuzzy workspace walk, plugin `@` providers, or remote
  backend listings); `commands.catalog` includes quick and skill pairs and
  skill bodies execute through `command.dispatch`/`slash.exec`, `/compress`
  uses the shared runtime manual-compress core, while plugin command
  discovery/dispatch and `/worktree` handling remain unported.

## Verification

CI needs no real terminal: `crates/tui/tests/app_tests.rs` drives the pure
`App` state machine and renders through Ratatui `TestBackend` (markdown
tables/math/images/diff, theme/queue persistence and recovery, gateway skin
colors/branding + `/skin` sync, statusbar placement/git branch/MCP/version/
background cards, picker search/bulk/rename/archive/delete/export/hidden/live
close/lineage grouping, transcript search/help panels and shortcuts,
clipboard/export effects, palette ranking and the model picker, dynamic
catalog/completion palette + dispatch fallback, approval
paging/metadata/tell/history/smart-deny, progressive clarify lock/timeout
transcripts, recent auto-resume, theme config sync, subagent roster/tail/steer/
interrupt panel and dock actions, todo panel/goal/loop bars/context gauge/
activity spinner/statusbar modes, interactive queue editor, paste chips and
`$EDITOR` effects, clarify revisit/multi-select Other, `/title`/`/undo`/
`/backtrack`/`/compress` preview/focus/here/`/fork`/`/personality`/`/worktree`
seams, vault.save_login structured answers and dispatch alias/skill/plugin/
quick payloads); new unit tests in
`crates/tui/src/{skin,dock,editor,paste,clipboard}.rs` cover deterministic skin
parsing/hex colors and git-branch detection plus formatting/window/editor
resolution/paste span math and OSC 52 parsing/fallback ladder.
`crates/tui/tests/loopback.rs` exercises the real client loop and app
driver against `hermes-rpc` servers over stdio duplex and WebSocket loopback,
including streaming text/tool events, session list/new/resume, catalog/path
completion, config-driven recent resume/theme sync, skin/personality config
sync, quick-alias and skill command dispatch, progressive clarify and
tell-then-deny approval, picker search/rename/export/archive/delete,
server→client request responses, protocol noise, disconnect erroring,
replay-based reconnect recovery, subagent roster/tail/steer/interrupt actions
against a live registry; and todo/context projection.
`crates/rpc/tests/tui_completion_config.rs` covers bounded `complete.path`,
theme/auto-resume/skin/personality config, ready-frame skin name, hidden
session listing, `session.undo` prefill, quick/skill command catalog,
completion, resolve and dispatch plus `session.most_recent`;
`crates/rpc/tests/todo_projection.rs` covers history-derived `todo_state`,
`todo.updated`, effective context fields and `session.stats` parity. See
`docs/parity/TUI_RICH_DEPTH_PARITY.md` for the rich-depth parity details.
