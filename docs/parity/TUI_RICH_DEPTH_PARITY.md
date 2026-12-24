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
`ui-tui/src/app/slash/registry.ts`, `ui-tui/src/content/hotkeys.ts`,
`ui-tui/src/__tests__/{markdown,mathUnicode,themeBoot,contentTables,canonicalSessionPicker,clipboard}.test.*`,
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

### Slash palette

- Added `/search` (`/find`) and `/keys` (`/hotkeys`), `/theme` alias `/colors`;
  palette ranking now covers exact name/alias, name/alias prefix, name/alias
  substring, description substring, and fuzzy subsequence matches with stable
  ordering.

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
  toggle, transcript search/help panels/shortcuts, and palette ranking/aliases.
- `crates/tui/tests/loopback.rs`: app-driver picker search/rename/export/
  archive/unarchive/delete against a real loopback `hermes-rpc` fixture server.
- `crates/rpc/tests/session_methods.rs`: stored-session title/history/archive
  and `include_archived` listing round-trip.

## Remaining gaps (explicitly bounded)

- Full upstream theme/skin pipeline remains unported: gateway skin colors,
  OSC 10/11 terminal probes, truecolor forcing, and `config.yaml`
  `display.tui_theme` sync (this port persists a local `tui-state.json` pin).
- Rich markdown beyond this subset: ANSI color passthrough, emoji presentation
  normalization, footnotes reflow, full inline image/kitty/sixel/terminal
  graphics, file/image attachments, clipboard images and startup images.
- OSC 52 clipboard helpers are implemented/tested but not wired as a runtime
  fallback when native clipboard tools fail; `/paste` and clipboard-image
  attachment are still absent; `/save` JSON/HTML/redact formats are unported.
- Session picker does not switch among background live sessions/close live
  rows, show compression lineage, virtualize very large lists beyond the
  rendered window, or toggle hidden-session storage (`session.set_hidden`).
- Transcript search scans rendered transcript text only (not tool args or
  streaming deltas) and help/search panels are viewport-bounded without their
  own scrollbars; inline transcript selection/mouse copy remains unported.
- Interactive queue editor keys/panel (`queuedMessages` window/editing cursor),
  input-history editor, and server-queued `prompt.cancel` rows remain unported;
  queue persistence covers the local client queue only.
- CLI entry points were inspected for profile/state conventions but no CLI
  flags or subcommands were added; the TUI binary remains the entry point.

## Verification

CI needs no real terminal: `cargo test -p hermes-tui` runs the deterministic
`App`/`TestBackend` and loopback suites; `cargo test -p hermes-rpc --test
session_methods --test method_coverage` covers the RPC session projections.
