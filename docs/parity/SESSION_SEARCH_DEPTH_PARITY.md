# Session search depth parity

Source: pinned upstream `tools/session_search_tool.py`, `persistence/sqlite/conversation/_store/search.py`,
`persistence/sqlite/conversation/_store/titles.py`, `tests/tools/test_session_search*.py` and
`tests/tools/test_session_search_profile_scope.py`. Canonical Rust modules:
`crates/tools/src/session_search.rs` (tool shapes/schema/formatting) and
`crates/sqlite/src/session_search.rs` (read-only FTS5 snapshot reader), wired through
`crates/tools/src/dispatcher.rs`.

## Implemented

### Live-session binding

- `Tools::scope_process_registry` / `with_process_registry` now bind the active session id, and the
  dispatcher passes it into `SessionSearch::invoke_with_current_session`. `session_search` therefore
  gets upstream's `current_session_id` behavior (hide live rows, current-lineage scroll guard,
  current-branch browse hiding, same-lineage disclosure/any-term retry) without requiring a rebuilt
  tool instance. RPC process views also scope `execute_code` owner to the request session.
- `SessionSearch::with_current_session_id` remains as the builder/test seam.

### Discovery: title matches, echo filtering and any-term relaxation

- Title matches (`resolve_by_title`) resolve the newest `"<title> #N"` continuation (except the
  canonical `Bot Chat` exact title), strip model-quoted titles, re-check the time window/excluded
  ids/current-lineage live-context guard, skip hidden sources, redact derived content/title, shape
  bookends/window with the upstream 1200/4000 caps, and return `matched_role: "session_title"`,
  `detail: "full"`, the matched session's metadata and `parent_session_id` for continuation roots.
  The title entry joins lineage dedup and `sessions_searched`.
- Search-echo detection treats text-less assistant rows whose tool calls are only
  `session_search`/`tool_search` (or a `tool_call` bridge whose nested calls are all recall lookups)
  as history-less: they no longer shadow real sessions, are not counted as hidden same-lineage
  evidence, and do not block the any-term retry. Malformed bridge names fail safe as history.
- When all exact-AND hits are skipped (caller's own live rows or recall echoes), discovery retries
  once with `any_term_query` and returns `relaxed_from` plus upstream's
  "No other session matched every term; showing sessions that match any term." message. Hidden
  lineage disclosures remain the answer when present.

### Cross-profile reads and profile links

- The schema now exposes `profile`; `session_id` accepts `profile/id` and
  `@session:<profile>/<id>` values, and `profile=` wins when both are present. Named profiles resolve
  read-only through `Profiles::at(...).show_details(...)` (invalid/nonexistent names return
  `profile '<name>': ...`); cross-profile reads never create or write another store and report the
  profile-carrying `link` (`@session:<profile>/<id>`).
- Bare-id misses in the caller's profile return upstream's recovery hint
  (`pass profile=<name> ... @session:<profile>/<id> link`), with a confined-profile variant for
  routed secondary tenants. `SessionSearch::with_confined_cross_profile(true)` enforces upstream's
  "default profile only" boundary and strips the profile hint; the default remains permissive like a
  standalone/default-profile process.

### Browse preview redaction

- Browse previews are shaped to upstream's 60-character crop plus `...`, drop a trailing word cut at
  the crop boundary before strict redaction (so fixed-length keys cut below their pattern length
  don't leak), and collapse newlines; short previews such as `wait...` are preserved.

### Absolute `when` format and deferred index rebuild status

- Session timestamps render through upstream's `_format_timestamp` shape
  (`%B %d, %Y at %I:%M %p` in local time, `"unknown"` for missing/non-positive values) for
  discovery/title/scroll/browse results and hidden-lineage activity.
- `SessionReader::fts_rebuild_status` reads `state_meta`'s `fts_rebuild_high_water` /
  `fts_rebuild_progress` rows read-only and reports `{total, indexed, percent}` (clamped at
  100%, quiet when absent/zero/unreadable). Discovery responses attach upstream's
  `index_rebuild: {percent, note}` progress note when a rebuild is pending.

## Tests

- `crates/tools/src/session_search.rs`: title-match discovery hydration/redaction/quoted-title and
  newest numbered continuation; own live rows + recall echo any-term relaxation with `relaxed_from`;
  search-echo vs deferred `tool_call` bridge history; hidden predecessor echo not disclosed/not
  blocking retry; browse preview crop/key cleanup; profile argument / embedded link / invalid &
  missing profile / confined-tenant refusal; dispatcher-bound current session end-to-end.
- `crates/sqlite/src/session_search.rs`: `resolve_by_title` continuation preference and canonical
  `Bot Chat` exact resolution; deferred FTS rebuild status from `state_meta` (missing table/zero
  high-water quiet, percent clamp).
- `crates/tools/src/session_search.rs`: absolute `when` format + unknown fallback; discovery
  `index_rebuild` progress payload/note.

## Bounded gaps

- Cross-profile confinement is an explicit `SessionSearch` seam; the runtime's routed-turn/launch
  policy plumbing is not present in this crate, so callers that multiplex secondary profiles must set
  it themselves (all other profile reads are read-only and name-gated).
- `resolve_by_title` scans loaded metadata rather than upstream's SQL LIKE ordering and does not
  implement archived-canonical-Bot-Chat release semantics (archived columns are not part of the
  reader's `SessionMeta`).
- Skill-invocation preview summarization (`describe_skill_invocation`) is not ported. The FTS
  rebuild status is read from the store's `state_meta` rows; this port has no background rebuild
  worker of its own.

## Added / moved / deleted files

Added: `docs/parity/SESSION_SEARCH_DEPTH_PARITY.md`. Moved: none. Deleted: none.

Modified: `crates/tools/src/session_search.rs`, `crates/sqlite/src/session_search.rs`,
`crates/sqlite/src/lib.rs`, `crates/tools/src/dispatcher.rs`.
