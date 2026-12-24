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
  `--title <title>` titles the auto-created session.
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
  restored on startup, with explicit env pins taking precedence. Palette colors
  drive transcript, tool, prompt, footer, picker and code highlighting styles.
- **Queue / steer editing**: `/queue [list|add <text>|edit <N> <text>|remove
  <N>|move <from> <to>|clear|steer <N>]` inspects and edits the local queue;
  `/steer <message>` (and `/queue steer <N>`) sends `session.steer` while a
  turn runs and falls back to local queueing when idle or rejected. The footer
  keeps the queued count and queue commands report status/rows in the
  transcript. Local queues are persisted per session in `tui-state.json` across
  mutations/drains and restored when that session is resumed.
- **Clipboard / export**: `/copy [N|all]` copies an assistant reply (or the
  full markdown transcript) via native platform clipboard commands (fallback
  ladder per OS, PowerShell base64 UTF-8 safe; read/OSC52 helpers exported);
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
  history (`↑/↓` when no palette), `Ctrl+C` interrupt → clear draft → exit,
  `Ctrl+D` exit, `Ctrl+L` new session, `Ctrl+F` search, `Ctrl+O` models,
  `Ctrl+X` sessions, `Ctrl+P` slash palette, `Ctrl+Home/End` transcript
  top/bottom.
- **Busy behavior**: plain input submitted while a turn is running queues
  locally (footer count); the next prompt drains automatically after
  `message.complete`. A server `4009 session busy` reply also queues locally.
- **Slash palette**: local `/` completion (`Tab`, `Shift+Tab`, `↑/↓`, `Enter`
  applies a non-exact prefix; footer hints) for `/help`, `/keys` (`/hotkeys`),
  `/search` (`/find`), `/new` (`/clear`, `/reset`), `/resume` (`/sessions`),
  `/status`, `/stop` (`/interrupt`), `/queue` (`/q`), `/steer` (`/s`),
  `/models`, `/theme` (`/colors`), `/copy`, `/export` (`/save`), `/quit`
  (`/exit`). Matching ranks exact name/alias, name/alias prefix, name/alias
  substring, description substring and fuzzy subsequence matches, shows
  aliases in palette rows and help. Unknown slash commands fall through to
  `slash.exec`; `!cmd` falls through to `shell.exec`; both surface the
  gateway's `-32601` gap as an error line.
- **Prompts (server→client requests)**: `approval` (choices from explicit
  `choices` / `allow_permanent` / `allow_session` / `smart_denied`, `↑/↓`,
  `1-N`, `o/s/a/d` quick keys, `Enter`, `Esc`/`Ctrl+C` deny), `clarify` (batch
  questions, numbered choices, free-text "Other", multi-select via Space with
  JSON-array answer string, prefilled reconnect `answers`, `Tab`/`Shift+Tab`
  question switching, `Esc` cancel-all), `sudo`, `secret`,
  `vault.unlock_prompt`, `vault.code` (masked where appropriate, `Enter`
  submits `{value}`, `Esc`/`Ctrl+C` sends empty value). `request.cancel` removes
  the card. Unsupported request methods are declined immediately with
  `-32601` using upstream's unknown-method text. `client.capabilities` is sent
  on every connection with `server_requests: true` and client identity.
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
- **Status/footer**: connection state (connecting/connected/reconnecting n/3/
  disconnected), session title or short id, model/provider, running/ready,
  queued count, token total, notice/hints, modal prompt/picker/panel controls.
  The session picker shows pinned/archived markers from richer `session.list`
  rows.

## Unported upstream UI features

- Ink renderer internals: React reconciler, `Static` viewport, render caches,
  mouse hit-testing/selection/clipboard/OSC52 runtime fallback, bracketed-paste
  handling, hyperlinks, focus graph, resize coalescing, and terminal-keyboard
  setup.
- Full theming/skin pipeline (gateway `gateway.ready` skin colors/branding,
  `config.yaml` `display.tui_theme` sync, OSC 10/11 probes, truecolor forcing),
  i18n catalogs and locale selection. Local `/theme` persists to
  `tui-state.json` rather than `config.yaml`.
- Advanced markdown/terminal media beyond the bounded subset: ANSI color
  passthrough, emoji presentation normalization, inline images/kitty/sixel/
  terminal graphics, file/image attachments, clipboard images, startup images;
  transcript search covers rendered entries only and panels are not scrollable.
- Full slash catalog / `commands.catalog` / `complete.slash` / `complete.path`,
  skills and plugins hubs, reasoning/fast controls, config sync, `/billing` /
  credits / subscription / free-tier overlays, connectors and vault management
  overlays, onboarding/setup wizard, `/compress`, `/branch`, `/undo`/`/rewind`/
  backtrack, `/title`, `/worktree`, `/personality`, voice/wake/pet/battery/
  usage overlays, debug overlays. The local `/models` picker covers only the
  flat `model.options` -> `config.set model` path.
- Subagent roster/dock (`subagent.list`/`tail`/`steer`/`interrupt`), todo
  panel, activity charms/verbs/faces/spinners, goal bar, loop bar, prompt cache
  timers, context gauge, rich status rule (battery, git branch, MCP count,
  active subagent count, version/update badge), statusbar modes.
- Interactive queue editor keys/panel (editing is via `/queue` slash commands,
  though local queues now persist/restore), input-history editor (`Ctrl+G`
  `$EDITOR`), paste expansion, inline `{!cmd}` shell interpolation, `!cmd`
  execution (client sends `shell.exec`, unported in `hermes-rpc`),
  destructive-command confirmations for slash commands, active-session
  switcher/background session cards, usage tick notifications, protocol-error
  gateway diagnostics beyond the notice, session polling/recent-session
  auto-resume (`session.most_recent` unported), hidden-store toggle and
  compression-lineage grouping in the picker.
- Approval extras: command paging (`v`), paged long commands, "No, and tell
  Hermes…" steer-then-deny flow, smart-deny explanatory copy, approval
  decision history. Esc/deny is supported.
- Clarify extras: progressive per-question `clarify.lock` RPC (unported
  server-side; the client sends one final `{answers, outcome}` response),
  `timed_out` client outcome handling, abandoned-form transcript formatting,
  clarify-specific tool-complete/result presentation beyond generic tool rows.
- Prompt extras: `vault.save_login` (requires structured JSON answer) is
  declined `-32601`; desktop/window/preview/terminal/tour/theme/connection/
  setup server requests are declined `-32601`; secret/sudo batch variants and
  prompt bell/sound are absent.
- Session picker extras: live-session close/activation, hidden-store toggle,
  compression-lineage grouping, preview wrapping, large-list virtualization
  beyond the rendered window (1-9 quick pick and rendered window scroll are
  bounded), and canonical revision-fenced `session.mutate` delete.
- Clipboard/export extras: OSC 52 runtime fallback when native tools fail
  (builders are exported/tested only), `/paste`, clipboard-image attachment,
  JSON/HTML `/save` formats and redaction flags.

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
  `/queue`, persisted per session in `tui-state.json` and restored on resume;
  they are sent one at a time after `message.complete`. `session.steer` is
  best-effort (rejected/ended turns requeue locally); upstream's full pending
  input destination migration and busy-admission redirect semantics are not
  ported.
- **Slash commands** are a static local subset. The palette ranks command
  names/aliases by exact/prefix/substring/fuzzy match and descriptions by
  substring; `/re` can still match both `resume` and alias `reset`. There are
  no dynamic `commands.catalog` entries or argument completions. `/status`
  shows only the bounded `session.status` output from `hermes-rpc`, not
  upstream's full rendered status/billing/context dashboard.
- **Theme persistence** is local `tui-state.json` (`--state-dir` /
  `--profile-root` / `HERMES_HOME` / `~/.hermes`), not `config.yaml`; explicit
  `HERMES_TUI_THEME` / `HERMES_TUI_LIGHT` env pins outrank the persisted pin.
- **Input rendering** clips long single-line drafts horizontally (no horizontal
  scroll), shows at most five composer rows, and has no selection/copy. Cursor
  position is placed for the visible composer line.
- **Prompt rendering** is text-first and viewport-bounded (prompt panel max 14
  rows; approval commands are not paged). Long clarify question/answer text is
  clipped/wrapped within the panel.

## Protocol gaps inherited from / interacting with `hermes-rpc`

- `hermes-rpc` now emits real `approval`/`clarify` server requests from profile
  turns (and exposes the sudo/secret/vault value-prompt transport), re-delivers
  `open_requests` on resume/replay, and emits `request.cancel` on
  timeout/interrupt/close/disconnect. It advertises only that subset in
  `client.capabilities`; desktop window/preview/tour/theme requests remain
  unsupported and are declined `-32601`.
- Unported methods used by fallthrough paths (`slash.exec`, `shell.exec`,
  `complete.slash`, `complete.path`, `commands.catalog`, `session.most_recent`,
  voice/connector/billing/etc.) answer `-32601`; the client shows those errors
  rather than hiding them. `hermes-rpc` now supports a bounded `config.get`/
  `config.set` (model/reasoning/busy) and `session.branch`/fork/mutate subset,
  though this TUI's slash palette still routes them through `slash.exec`.
- `session.resume` snapshots do not carry `inflight`, `queued`,
  `pending_approval`, `open_requests`, `todo_state` or auto-continue state;
  `session.create` rejects seed messages and branching; busy `prompt.submit`
  returns `4009`; `tool.start`/`tool.complete` carry only call id/name (no call
  args, result previews, durations or todo snapshots; blocked results can carry
  `{blocked:true}`); `gateway.ready` carries an empty skin and
  `change_events: false`; WebSocket has no auth ticket/subprotocol negotiation
  and no `connection.request`/hosted-room/canonical transport surface.
- `session.status` returns the bounded text summary only; tool/skill/model
  inventories in `session.info` are empty/partial projections. `session.list`
  accepts `include_archived` and projects `pinned`/`archived`; `session.title`
  and `session.history` now resolve stored (non-live) sessions as well as live
  ones, while canonical lineage/cursor/pin fields remain absent.
- `request.cancel` and replay `open_requests` are now produced by `hermes-rpc`
  and parsed by the client; the client still sends one final clarify response
  rather than progressive `clarify.lock` calls.

## Verification

CI needs no real terminal: `crates/tui/tests/app_tests.rs` drives the pure
`App` state machine and renders through Ratatui `TestBackend` (markdown
tables/math/images/diff, theme/queue persistence and recovery, picker
search/bulk/rename/archive/delete/export, transcript search/help panels and
shortcuts, clipboard/export effects, palette ranking and the model picker);
`crates/tui/tests/loopback.rs` exercises the real client loop and app driver
against `hermes-rpc` servers over stdio duplex and WebSocket loopback,
including streaming text/tool events, session list/new/resume, picker
search/rename/export/archive/delete, server→client request responses, protocol
noise, disconnect erroring and replay-based reconnect recovery. See
`docs/parity/TUI_RICH_DEPTH_PARITY.md` for the rich-depth parity details.
