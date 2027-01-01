//! The model-facing `session_search` tool: conversation recall over the profile store.
//!
//! Ports the five shapes of upstream `tools/session_search_tool.py`: discovery (FTS5 ranked,
//! adaptive/full hydration with bookends), scroll (anchored window), search-in-session
//! (compression-lineage scoped, one result per message), read (whole or head/tail) and
//! browse (recent sessions).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use hermes_sqlite::{
    DEMOTED_SOURCES, HIDDEN_SOURCES, MessageSearchHit, MessageSearchOptions, SessionMessage,
    SessionMeta, SessionReader,
};
use regex::Regex;
use serde_json::{Map, Value, json};

pub const TOOL: &str = "session_search";

const READ_MAX_CONTENT: usize = 2000;
const SCROLL_TOOL_ROW_MAX: usize = 1500;
const SCROLL_TEXT_MAX: usize = 8000;
const TOOL_ARGS_PREVIEW: usize = 200;
const ANCHOR_TOOL_ARGS_MAX: usize = 2000;
const BOOKEND_MAX_CHARS: usize = 1200;
const WINDOW_MAX_CHARS: usize = 4000;
const DISCOVER_SCAN_LIMIT: usize = 300;
const EXCLUDE_SESSION_IDS_CAP: usize = 20;
const SNIPPET_BEFORE: usize = 100;
const SNIPPET_AFTER: usize = 200;
const DATA_URL_PLACEHOLDER: &str = "[inline data omitted]";
const RESUME_HINT: &str = "To resume one: `hermes --resume <session_id>`; it opens the latest continuation, so any session_id from its lineage works.";
const LINK_HINT: &str = "When referring the user to a session, write its `link` value verbatim inline mid-sentence (it renders as a titled link) — never as markdown, in backticks, on its own line, or next to the title/id/date. To read more around a compact result, scroll: session_search(session_id=..., around_message_id=match_message_id).";

static DATA_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^data:[^\s,]*;base64,").expect("data URL pattern"));
static RELATIVE_BOUND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d+)\s*(h|d|w)$").expect("relative bound pattern"));

struct SearchShape<'a> {
    query: &'a str,
    roles: Option<Vec<String>>,
    limit: usize,
    sort: Option<&'a str>,
    detail: &'a str,
    after: Option<f64>,
    before: Option<f64>,
}

/// Upstream `SESSION_SEARCH_SCHEMA` for the shapes this port serves.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": "Search or read past Hermes conversations (FTS5), or scroll inside one. Five shapes, picked by args: `query` = discovery (top-N matching sessions, top result fully hydrated); `session_id` + `around_message_id` = scroll (window of messages around an anchor); `query` + `session_id` = search inside that session's compression lineage (matching messages, with ids to scroll around); `session_id` alone = read a whole session; no args = browse recent sessions. Results are actual DB messages, no LLM. Searches conversation history ONLY — when the user gave a direct source (URL, file, contact, live system), inspect that first; never conclude 'not found' from history alone. Use for questions about past conversations: 'what did we do about X', 'where did we leave Y'. When referring the user to a session, write its `link` value verbatim inline (it renders as a titled link).",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query (discovery shape). Keywords, phrases, or boolean expressions to find in past sessions. With session_id, searches inside that session's compression lineage. Omit to browse recent sessions. Ignored when session_id + around_message_id are set (scroll shape)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max sessions to return. Discovery defaults to 3; browse/no-args defaults to 10. Bump discovery to 5–10 when the topic likely spans several sessions and you want to pick the right one to scroll into.",
                    "maximum": 10
                },
                "sort": {
                    "type": "string",
                    "enum": ["newest", "oldest"],
                    "description": "Discovery shape only. Temporal bias on top of FTS5 ranking: omit for relevance-only (exploratory recall), 'newest' for \"where did we leave X\", 'oldest' for \"how did X start\"."
                },
                "detail": {
                    "type": "string",
                    "enum": ["adaptive", "full"],
                    "description": "Discovery shape only. 'adaptive' fully hydrates the top-ranked result and returns only the exact anchor message for lower-ranked results. 'full' returns bookends and the complete anchored window for every result.",
                    "default": "adaptive"
                },
                "after": {
                    "type": "string",
                    "description": "Discovery shape only. Inclusive lower bound on session start time. ISO date/datetime (e.g. 2026-06-01) or relative duration (7d, 24h, 2w = within the last N). Use only when the user names a time frame. sort is a ranking bias, not a bound."
                },
                "before": {
                    "type": "string",
                    "description": "Discovery shape only. Exclusive upper bound on session start time. ISO date/datetime (a date-only value is midnight UTC that day) or relative duration (7d = older than a week). Use only when the user names a time frame."
                },
                "exclude_session_ids": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Discovery shape only. Session ids already inspected this task. Those sessions and their lineage are omitted so a later query explores instead of repeating the same hit.",
                    "maxItems": EXCLUDE_SESSION_IDS_CAP
                },
                "session_id": {
                    "type": "string",
                    "description": "Session to scroll, search, or read. Use the session_id returned from a prior discovery call. With around_message_id: scroll. With query: search its compression lineage; each hit's session_id is the one to scroll. Alone: read it whole."
                },
                "around_message_id": {
                    "type": "integer",
                    "description": "Scroll shape. Message id to center the window on — use match_message_id from a discovery result, or any id from a prior window."
                },
                "window": {
                    "type": "integer",
                    "description": "Scroll shape only. Messages to return on each side of the anchor (anchor itself always included).",
                    "default": 5,
                    "minimum": 1,
                    "maximum": 20
                },
                "role_filter": {
                    "type": "string",
                    "description": "Optional. Comma-separated roles to include. Discovery defaults to 'user,assistant' (tool output is usually noise). Pass 'user,assistant,tool' to include tool output (debugging tool behaviour) or 'tool' to search tool output only."
                },
                "profile": {
                    "type": "string",
                    "description": "Optional. Read sessions from another Hermes profile's database (read-only). Use when resolving an `@session:<profile>/<id>` link: pass the profile segment here with session_id as the id segment. Omit to use the current profile."
                }
            },
            "required": []
        }
    })
}

/// The tool instance bound to one profile.
pub type RebuildStatusProvider =
    std::sync::Arc<dyn Fn() -> Option<hermes_sqlite::RebuildStatus> + Send + Sync>;

pub struct SessionSearch {
    profile: PathBuf,
    current_session_id: Option<String>,
    confined_cross_profile: bool,
    rebuild_status: Option<RebuildStatusProvider>,
}

/// The resolved store and guard context for one call.
struct SearchContext<'a> {
    profile: &'a Path,
    link_profile: Option<&'a str>,
    current_session: Option<&'a str>,
    profile_named: bool,
}

struct ResolvedProfile {
    path: PathBuf,
    link_profile: Option<String>,
    profile_named: bool,
}

impl SessionSearch {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            current_session_id: None,
            confined_cross_profile: false,
            rebuild_status: None,
        }
    }

    /// Bind the asking session so same-lineage live-context hiding and scroll guards apply.
    pub fn with_current_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.current_session_id = Some(session_id.into());
        self
    }

    /// Confine cross-profile reads to the current profile (a routed secondary tenant).
    /// Mirrors upstream `_cross_profile_reads_confined`; standalone/default callers allow
    /// explicit `profile=` reads so `@session:<profile>/<id>` links resolve.
    pub fn with_confined_cross_profile(mut self, confined: bool) -> Self {
        self.confined_cross_profile = confined;
        self
    }

    /// Inject the background index rebuild status seam (a host with its own rebuild worker can
    /// supply progress; `None` falls back to the store's `state_meta` rows).
    pub fn with_rebuild_status_provider(mut self, provider: RebuildStatusProvider) -> Self {
        self.rebuild_status = Some(provider);
        self
    }

    fn rebuild_status(&self, reader: &SessionReader) -> Option<hermes_sqlite::RebuildStatus> {
        match self.rebuild_status.as_ref() {
            Some(provider) => provider(),
            None => reader.fts_rebuild_status(),
        }
    }

    /// Dispatch the shape selected by the arguments (scroll wins over query, then read,
    /// search-in-session, browse and discovery).
    pub fn invoke(&self, arguments: &Value) -> String {
        self.invoke_with_current_session(arguments, None)
    }

    /// Dispatch with the live turn's session id (the dispatcher supplies its bound session).
    pub fn invoke_with_current_session(
        &self,
        arguments: &Value,
        current_session_id: Option<&str>,
    ) -> String {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let raw_session_id = arguments
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let (embedded_profile, session_id) = parse_session_link(raw_session_id);
        let explicit_profile = arguments
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let requested_profile = explicit_profile.or(embedded_profile);

        let resolved = match self.resolve_profile(requested_profile.as_deref()) {
            Ok(resolved) => resolved,
            Err(message) => {
                let name = requested_profile.as_deref().unwrap_or_default();
                return tool_error(&format!("profile '{name}': {message}"));
            }
        };
        let context = SearchContext {
            profile: &resolved.path,
            link_profile: resolved.link_profile.as_deref(),
            current_session: if resolved.profile_named {
                None
            } else {
                current_session_id.or(self.current_session_id.as_deref())
            },
            profile_named: resolved.profile_named,
        };
        let around_present = arguments
            .get("around_message_id")
            .is_some_and(|value| !value.is_null());
        if !session_id.is_empty() && around_present {
            let Some(around) = parse_i64(arguments.get("around_message_id")) else {
                return tool_error("scroll requires integer around_message_id");
            };
            let window = clamp_int(arguments.get("window"), 5, 1, 20);
            return self.scroll(&context, &session_id, around, window);
        }
        if !session_id.is_empty() && query.is_empty() {
            return self.read(&context, &session_id);
        }
        let limit = clamp_int(
            arguments.get("limit"),
            if query.is_empty() { 10 } else { 3 },
            1,
            10,
        );
        if query.is_empty() {
            return self.browse(&context, limit);
        }
        let sort = match arguments.get("sort").and_then(Value::as_str) {
            Some(value) if value.trim().eq_ignore_ascii_case("newest") => Some("newest"),
            Some(value) if value.trim().eq_ignore_ascii_case("oldest") => Some("oldest"),
            _ => None,
        };
        let after = match parse_bound(arguments.get("after").and_then(Value::as_str)) {
            Ok(value) => value,
            Err(message) => return tool_error(&message),
        };
        let before = match parse_bound(arguments.get("before").and_then(Value::as_str)) {
            Ok(value) => value,
            Err(message) => return tool_error(&message),
        };
        let roles = arguments
            .get("role_filter")
            .and_then(Value::as_str)
            .map(|filter| {
                filter
                    .split(',')
                    .map(str::trim)
                    .filter(|role| !role.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|roles| !roles.is_empty());
        let detail = if arguments
            .get("detail")
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("full"))
        {
            "full"
        } else {
            "adaptive"
        };
        let exclude = normalize_exclude(arguments.get("exclude_session_ids"));
        let shape = SearchShape {
            query,
            roles,
            limit,
            sort,
            detail,
            after,
            before,
        };
        if !session_id.is_empty() {
            return self.search_in_session(&context, &session_id, &shape);
        }
        self.discover(&context, &shape, &exclude, None, false)
    }

    fn resolve_profile(&self, requested: Option<&str>) -> Result<ResolvedProfile, String> {
        let Some(requested) = requested else {
            return Ok(ResolvedProfile {
                path: self.profile.clone(),
                link_profile: None,
                profile_named: false,
            });
        };
        let canonical = hermes_config::profiles::normalize_name(requested)
            .map_err(|error| error.to_string())?;
        let current_name = profile_name_of(&self.profile);
        if self.confined_cross_profile && current_name != "default" && canonical != current_name {
            return Err(
                "this profile may only search its own sessions; reading another profile's sessions is limited to the default profile"
                    .to_owned(),
            );
        }
        let profiles = hermes_config::profiles::Profiles::at(self.profile.clone())
            .map_err(|error| error.to_string())?;
        let details = profiles
            .show_details(&canonical)
            .map_err(|_| format!("profile '{canonical}' does not exist"))?;
        if !details.path.is_dir() {
            return Err(format!("profile '{canonical}' does not exist"));
        }
        Ok(ResolvedProfile {
            path: details.path,
            link_profile: Some(canonical),
            profile_named: true,
        })
    }

    fn read(&self, context: &SearchContext<'_>, session_id: &str) -> String {
        let reader = match SessionReader::open(context.profile) {
            Ok(Some(reader)) => reader,
            Ok(None) => return tool_error(&self.missing_read_error(context, session_id)),
            Err(error) => return tool_error(&error.to_string()),
        };
        let Some(meta) = reader.metadata(session_id) else {
            return tool_error(&self.missing_read_error(context, session_id));
        };
        let rows = match reader.transcript(session_id) {
            Ok(rows) => rows,
            Err(error) => return tool_error(&format!("failed to load session: {error}")),
        };
        let shaped = rows
            .iter()
            .map(|message| {
                shape_message(
                    message,
                    None,
                    Some(READ_MAX_CONTENT),
                    false,
                    Some(ANCHOR_TOOL_ARGS_MAX),
                )
            })
            .collect::<Vec<_>>();
        let total = shaped.len();
        let head = 20.min(total);
        let tail = 10.min(total.saturating_sub(head));
        let truncated = total > head + tail;
        let messages = if truncated {
            shaped[..head]
                .iter()
                .chain(shaped[total - tail..].iter())
                .cloned()
                .collect::<Vec<_>>()
        } else {
            shaped
        };
        let mut result = json!({
            "success": true,
            "mode": "read",
            "session_id": session_id,
            "link": session_link(session_id, context.link_profile),
            "session_meta": session_meta_block(&meta),
            "message_count": total,
            "truncated": truncated,
            "messages": messages
        });
        if truncated {
            insert(
                &mut result,
                "message",
                json!(format!(
                    "Session has {total} messages; showing first 20 + last 10. Pass around_message_id (any id above) to scroll the middle."
                )),
            );
        }
        result.to_string()
    }

    fn missing_read_error(&self, context: &SearchContext<'_>, session_id: &str) -> String {
        if context.profile_named {
            format!("session_id not found: {session_id}")
        } else if self.confined_cross_profile {
            format!("session_id not found in this profile: {session_id}")
        } else {
            format!(
                "session_id not found in this profile: {session_id}. If it belongs to another profile, pass profile=<name> (or the @session:<profile>/<id> link)."
            )
        }
    }

    fn scroll(
        &self,
        context: &SearchContext<'_>,
        session_id: &str,
        around: i64,
        window: usize,
    ) -> String {
        let reader = match SessionReader::open(context.profile) {
            Ok(Some(reader)) => reader,
            Ok(None) => return tool_error(&format!("session_id not found: {session_id}")),
            Err(error) => return tool_error(&error.to_string()),
        };
        let state = match reader.message_state(around) {
            Ok(state) => state,
            Err(error) => return tool_error(&error.to_string()),
        };
        let owning = state.as_ref().map(|state| state.session_id.clone());
        if let Some(current) = context.current_session {
            let anchor_session = owning.as_deref().unwrap_or(session_id);
            if reader
                .anchor_in_current_live_context(around, anchor_session, current)
                .unwrap_or(false)
            {
                return tool_error(
                    "scroll rejected: anchor lives in the current session lineage (already in your active context)",
                );
            }
        }
        let Some(mut meta) = reader.metadata(session_id) else {
            return tool_error(&format!("session_id not found: {session_id}"));
        };
        let mut effective_session = session_id.to_owned();
        let mut view = match reader.read_around(&effective_session, around, window) {
            Ok(view) => view,
            Err(error) => return tool_error(&format!("failed to load messages: {error}")),
        };
        let mut warning: Option<String> = None;
        if view.window.is_empty()
            && let Some(owner) = owning.as_deref()
            && owner != session_id
            && reader.same_lineage(session_id, owner)
            && let Ok(rebound) = reader.read_around(owner, around, window)
            && !rebound.window.is_empty()
        {
            warning = Some(format!(
                "around_message_id {around} lives in {owner} (child of {session_id}); rebound transparently"
            ));
            view = rebound;
            effective_session = owner.to_owned();
            meta = reader.metadata(owner).unwrap_or(meta);
        }
        let mut around = around;
        if view.window.is_empty()
            && let Ok(Some((nearest, snapped))) =
                reader.snap_to_nearest(&effective_session, around, window, context.current_session)
        {
            warning = Some(format!(
                "around_message_id {around} is not in {effective_session}; scrolled to its nearest message, {nearest}"
            ));
            around = nearest;
            view = snapped;
        }
        if view.window.is_empty() {
            return tool_error(&format!(
                "around_message_id {around} not in session_id {effective_session}"
            ));
        }
        let messages = view
            .window
            .iter()
            .map(|message| {
                let max_content = if message.id == around {
                    None
                } else if message.role == "tool" {
                    Some(SCROLL_TOOL_ROW_MAX)
                } else {
                    Some(SCROLL_TEXT_MAX)
                };
                shape_message(message, Some(around), max_content, false, None)
            })
            .collect::<Vec<_>>();
        let mut result = json!({
            "success": true,
            "mode": "scroll",
            "session_id": effective_session,
            "around_message_id": around,
            "session_meta": session_meta_block(&meta),
            "window": window,
            "messages": messages,
            "messages_before": view.before,
            "messages_after": view.after,
            "hint": "Scroll forward: re-call with around_message_id = the LAST message's id; backward: the FIRST message's id (the boundary message repeats as an orientation marker). messages_before/messages_after < window means you've hit that end of the session."
        });
        if let Some(warning) = warning {
            insert(&mut result, "warning", json!(warning));
        }
        result.to_string()
    }

    fn discover(
        &self,
        context: &SearchContext<'_>,
        shape: &SearchShape<'_>,
        exclude_session_ids: &[String],
        relaxed_from: Option<&str>,
        early_empty: bool,
    ) -> String {
        let query = shape.query;
        let detail = shape.detail;
        let reader = match SessionReader::open(context.profile) {
            Ok(Some(reader)) => reader,
            Ok(None) => {
                return discover_payload(
                    query,
                    detail,
                    Vec::new(),
                    0,
                    None,
                    None,
                    discovery_relaxation(relaxed_from, early_empty),
                    None,
                );
            }
            Err(error) => return tool_error(&error.to_string()),
        };
        let mut excluded_roots: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for id in exclude_session_ids {
            excluded_roots.insert(id.clone());
            let root = reader.resolve_lineage(id);
            if !root.is_empty() {
                excluded_roots.insert(root);
            }
        }
        let current_root = context
            .current_session
            .map(|current| reader.resolve_lineage(current))
            .filter(|root| !root.is_empty());
        let title_result = title_match_result(
            &reader,
            query,
            current_root.as_deref(),
            shape.after,
            shape.before,
            &excluded_roots,
            context.link_profile,
        );

        let options = MessageSearchOptions {
            roles: Some(
                shape
                    .roles
                    .clone()
                    .unwrap_or_else(|| vec!["user".to_owned(), "assistant".to_owned()]),
            ),
            sort: shape.sort.map(str::to_owned),
            after_ts: shape.after,
            before_ts: shape.before,
            exclude_sources: Some(
                HIDDEN_SOURCES
                    .iter()
                    .map(|source| (*source).to_owned())
                    .collect(),
            ),
            limit: DISCOVER_SCAN_LIMIT,
            offset: 0,
            ..Default::default()
        };
        let mut raw = match reader.search_messages(query, &options) {
            Ok(hits) => hits,
            Err(error) => return tool_error(&error.to_string()),
        };
        // Demote cron rows below interactive ones before lineage dedup (stable within each class).
        raw.sort_by_key(|hit| {
            hit.source
                .as_deref()
                .is_some_and(|source| DEMOTED_SOURCES.contains(&source))
        });
        if raw.is_empty() && title_result.is_none() {
            return discover_payload(
                query,
                detail,
                Vec::new(),
                0,
                None,
                None,
                DiscoveryRelaxation::EarlyEmpty(relaxed_from),
                index_rebuild_payload(self.rebuild_status(&reader)),
            );
        }
        let mut seen_roots: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut results = Vec::new();
        if let Some((title_root, entry)) = title_result {
            seen_roots.insert(title_root);
            results.push(entry);
        }
        let mut chosen: Vec<(String, MessageSearchHit)> = Vec::new();
        let mut hidden_rows = 0usize;
        let mut hidden_sessions: Vec<Value> = Vec::new();
        for hit in raw {
            if seen_roots.len() >= shape.limit {
                break;
            }
            let raw_sid = hit.session_id.clone();
            let resolved = hit.lineage_root.clone();
            if excluded_roots.contains(&raw_sid) || excluded_roots.contains(&resolved) {
                continue;
            }
            let is_compacted = reader.is_compacted_message(hit.message_id).unwrap_or(false);
            if let Some(root) = current_root.as_deref()
                && resolved == root
                && !(reader.session_left_live_context(&raw_sid) || is_compacted)
            {
                // A predecessor row that only ran session_search holds no evidence:
                // don't disclose it as hidden history.
                if context.current_session != Some(raw_sid.as_str())
                    && !is_search_echo(&reader, &hit)
                {
                    hidden_rows += 1;
                    if !hidden_sessions
                        .iter()
                        .any(|entry| entry["session_id"].as_str() == Some(raw_sid.as_str()))
                    {
                        let meta = reader.metadata(&raw_sid);
                        hidden_sessions.push(json!({
                            "session_id": raw_sid,
                            "end_reason": meta.as_ref().and_then(|meta| meta.end_reason.clone()),
                            "last_activity": format_timestamp(meta.as_ref().and_then(|meta| meta.last_activity_at))
                        }));
                    }
                }
                continue;
            }
            if let Some(current) = context.current_session
                && raw_sid == current
                && !is_compacted
            {
                continue;
            }
            if !seen_roots.contains(&resolved) && is_search_echo(&reader, &hit) {
                continue;
            }
            if seen_roots.insert(resolved.clone()) {
                chosen.push((resolved, hit));
            }
        }
        // The asking session's own rows (or earlier recall calls) held the only all-terms
        // match and were skipped above. Retry once with an explicit OR query; a hidden-lineage
        // disclosure is kept as the answer instead.
        if seen_roots.is_empty()
            && hidden_rows == 0
            && relaxed_from.is_none()
            && let Some(any_term) = hermes_sqlite::any_term_query(query)
        {
            let retry_shape = SearchShape {
                query: &any_term,
                roles: shape.roles.clone(),
                limit: shape.limit,
                sort: shape.sort,
                detail: shape.detail,
                after: shape.after,
                before: shape.before,
            };
            return self.discover(
                context,
                &retry_shape,
                exclude_session_ids,
                Some(query),
                false,
            );
        }
        for (lineage_root, hit) in &chosen {
            let full = detail == "full" || results.is_empty();
            let result_detail = if full { "full" } else { "compact" };
            if let Some(entry) = hydrate_hit(
                &reader,
                lineage_root,
                hit,
                result_detail,
                context.link_profile,
            ) {
                results.push(entry);
            }
        }
        let hidden = (hidden_rows > 0).then(|| {
            json!({
                "count": hidden_rows,
                "sessions": hidden_sessions,
                "note": format!("{hidden_rows} matching message(s) in {} same-lineage session(s) were hidden because they are still treated as live context (unended). This can be a gateway session whose end-write was lost. To read one anyway, pass only its session_id: session_search(session_id=...).", hidden_sessions.len())
            })
        });
        discover_payload(
            query,
            detail,
            results,
            seen_roots.len(),
            hidden,
            Some(LINK_HINT),
            discovery_relaxation(relaxed_from, false),
            index_rebuild_payload(self.rebuild_status(&reader)),
        )
    }

    fn search_in_session(
        &self,
        context: &SearchContext<'_>,
        session_id: &str,
        shape: &SearchShape<'_>,
    ) -> String {
        let query = shape.query;
        let detail = shape.detail;
        let limit = shape.limit;
        let sort = shape.sort;
        let after = shape.after;
        let before = shape.before;
        let reader = match SessionReader::open(context.profile) {
            Ok(Some(reader)) => reader,
            Ok(None) => return tool_error(&self.missing_read_error(context, session_id)),
            Err(error) => return tool_error(&error.to_string()),
        };
        if reader.metadata(session_id).is_none() {
            return tool_error(&self.missing_read_error(context, session_id));
        }
        let mut scope = reader.compression_lineage(session_id);
        if scope.is_empty() {
            scope.push(session_id.to_owned());
        }
        let roles = shape
            .roles
            .clone()
            .unwrap_or_else(|| vec!["user".to_owned(), "assistant".to_owned()]);
        let own_sid = context
            .current_session
            .filter(|current| scope.iter().any(|segment| segment == current))
            .map(str::to_owned);
        let mut own_hits = Vec::new();
        if let Some(own) = own_sid.as_deref() {
            let options = MessageSearchOptions {
                roles: Some(roles.clone()),
                sort: sort.map(str::to_owned),
                after_ts: after,
                before_ts: before,
                compacted_in_session: Some(own.to_owned()),
                limit,
                offset: 0,
                ..Default::default()
            };
            match reader.search_messages(query, &options) {
                Ok(hits) => own_hits = hits,
                Err(error) => return tool_error(&error.to_string()),
            }
        }
        let others = scope
            .iter()
            .filter(|segment| Some(segment.as_str()) != own_sid.as_deref())
            .cloned()
            .collect::<Vec<_>>();
        let mut raw_others = Vec::new();
        if !others.is_empty() && own_hits.len() < limit {
            let options = MessageSearchOptions {
                roles: Some(roles.clone()),
                sort: sort.map(str::to_owned),
                after_ts: after,
                before_ts: before,
                session_ids: Some(others.clone()),
                limit: DISCOVER_SCAN_LIMIT,
                offset: 0,
                ..Default::default()
            };
            match reader.search_messages(query, &options) {
                Ok(hits) => raw_others = hits,
                Err(error) => return tool_error(&error.to_string()),
            }
            let mut seen_ids: std::collections::HashSet<i64> = own_hits
                .iter()
                .chain(raw_others.iter())
                .map(|hit| hit.message_id)
                .collect();
            if own_hits.len() < limit {
                for other in &others {
                    let options = MessageSearchOptions {
                        roles: Some(roles.clone()),
                        sort: sort.map(str::to_owned),
                        after_ts: after,
                        before_ts: before,
                        compacted_in_session: Some(other.clone()),
                        limit,
                        offset: 0,
                        ..Default::default()
                    };
                    if let Ok(archived) = reader.search_messages(query, &options) {
                        for hit in archived {
                            if seen_ids.insert(hit.message_id) {
                                raw_others.push(hit);
                            }
                        }
                    }
                }
            }
            if matches!(sort, Some("newest" | "oldest")) {
                let newest = sort == Some("newest");
                raw_others.sort_by(|left, right| {
                    let order = left.timestamp.total_cmp(&right.timestamp);
                    let order = if newest { order.reverse() } else { order };
                    order.then_with(|| left.message_id.cmp(&right.message_id))
                });
            }
        }
        let mut hits = own_hits;
        let mut live_skipped = 0usize;
        for hit in raw_others {
            if hits.len() >= limit {
                break;
            }
            if let Some(current) = context.current_session
                && reader
                    .anchor_in_current_live_context(hit.message_id, &hit.session_id, current)
                    .unwrap_or(false)
            {
                live_skipped += 1;
                continue;
            }
            hits.push(hit);
        }
        let mut results = Vec::new();
        for (index, hit) in hits.iter().enumerate() {
            let full = detail == "full" || index == 0;
            let result_detail = if full { "full" } else { "compact" };
            if let Some(entry) =
                hydrate_hit(&reader, &scope[0], hit, result_detail, context.link_profile)
            {
                results.push(entry);
            }
        }
        let mut result = json!({
            "success": true,
            "mode": "discover",
            "query": query,
            "detail": detail,
            "session_id": session_id,
            "results": results,
            "count": results.len(),
            "sessions_searched": scope.len(),
            "link_hint": "Results are matching messages inside this session. To read around one, scroll: session_search(session_id=<result session_id>, around_message_id=match_message_id)."
        });
        if results.is_empty() {
            let message = if live_skipped > 0 {
                "Matches exist only in your active context; nothing earlier in this session matched."
            } else {
                "No matching messages in this session. FTS5 ANDs all terms by default — broaden with OR (`alpha OR beta`) or prefix-match with `deploy*`."
            };
            insert(&mut result, "message", json!(message));
        }
        result.to_string()
    }

    fn browse(&self, context: &SearchContext<'_>, limit: usize) -> String {
        let entries = match hermes_sqlite::list_sessions(
            context.profile,
            &hermes_sqlite::SessionFilters {
                limit: (limit as u32).saturating_add(15),
                ..Default::default()
            },
        ) {
            Ok(entries) => entries,
            Err(error) => return tool_error(&error.to_string()),
        };
        let reader = SessionReader::open(context.profile).ok().flatten();
        let mut hidden: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let (Some(current), Some(reader)) = (context.current_session, reader.as_ref()) {
            hidden.insert(current.to_owned());
            let (root, has_compression) = reader.resolve_to_parent(current);
            if has_compression && !root.is_empty() {
                hidden.insert(root);
            }
        }
        let mut results = Vec::new();
        for entry in entries {
            if hidden.contains(&entry.session_id) {
                continue;
            }
            if results.len() >= limit {
                break;
            }
            let meta = reader
                .as_ref()
                .and_then(|reader| reader.metadata(&entry.session_id));
            results.push(json!({
                "session_id": entry.session_id,
                "when": when(entry.last_active),
                "source": entry.source,
                "title": entry.title.as_deref().map(redact_derived_text),
                "link": session_link(&entry.session_id, context.link_profile),
                "started_at": meta.as_ref().and_then(|meta| meta.started_at),
                "last_active": entry.last_active,
                "message_count": entry.message_count,
                "preview": entry.preview.as_deref().map(derived_preview).unwrap_or_default()
            }));
        }
        let sessions = results.clone();
        let count = results.len();
        json!({
            "success": true,
            "mode": "browse",
            "results": results,
            "sessions": sessions,
            "count": count,
            "message": format!("Showing {count} most recent sessions. Pass a query= to search, or session_id+around_message_id to scroll. {RESUME_HINT}")
        })
        .to_string()
    }
}

fn tool_error(message: &str) -> String {
    json!({"success": false, "error": message}).to_string()
}

fn insert(target: &mut Value, key: &str, value: Value) {
    if let Some(object) = target.as_object_mut() {
        object.insert(key.to_owned(), value);
    }
}

fn parse_session_link(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("@session:").unwrap_or(trimmed);
    match trimmed.split_once('/') {
        Some((profile, id)) if !id.is_empty() => {
            let profile = profile.trim();
            let profile = (!profile.is_empty()).then(|| profile.to_owned());
            (profile, id.to_owned())
        }
        _ => (None, trimmed.to_owned()),
    }
}

fn profile_name_of(profile: &Path) -> String {
    let parent_name = profile
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str());
    if parent_name == Some("profiles")
        && let Some(name) = profile.file_name().and_then(|name| name.to_str())
    {
        return name.to_owned();
    }
    "default".to_owned()
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok())),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn clamp_int(value: Option<&Value>, default: i64, low: i64, high: i64) -> usize {
    let parsed = parse_i64(value).unwrap_or(default);
    parsed.clamp(low, high) as usize
}

fn normalize_exclude(value: Option<&Value>) -> Vec<String> {
    let items: Vec<String> = match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
        if out.len() >= EXCLUDE_SESSION_IDS_CAP {
            break;
        }
    }
    out
}

fn parse_bound(value: Option<&str>) -> Result<Option<f64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if let Some(captures) = RELATIVE_BOUND_RE.captures(text) {
        let amount: i64 = captures[1].parse().map_err(|_| invalid_bound(value))?;
        let unit = match captures[2].to_ascii_lowercase().as_str() {
            "h" => 3600,
            "d" => 86400,
            "w" => 604800,
            _ => 0,
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        return Ok(Some((now - amount * unit) as f64));
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Ok(Some(parsed.timestamp() as f64));
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(midnight) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(Some(midnight.and_utc().timestamp() as f64));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Ok(Some(parsed.and_utc().timestamp() as f64));
        }
    }
    Err(invalid_bound(value))
}

fn invalid_bound(value: &str) -> String {
    format!(
        "invalid time bound: {value:?} (expected ISO date/datetime like 2026-07-01, or a relative duration like 7d, 24h, 2w)"
    )
}

/// Upstream `_format_timestamp`: local readable date (`%B %d, %Y at %I:%M %p`).
fn when(timestamp: f64) -> String {
    if timestamp <= 0.0 {
        return "unknown".to_owned();
    }
    chrono::DateTime::from_timestamp(timestamp as i64, 0)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%B %d, %Y at %I:%M %p")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn format_timestamp(timestamp: Option<f64>) -> String {
    timestamp.map(when).unwrap_or_else(|| "unknown".to_owned())
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn index_rebuild_payload(rebuild_status: Option<hermes_sqlite::RebuildStatus>) -> Option<Value> {
    let status = rebuild_status?;
    Some(json!({
        "percent": status.percent,
        "note": format!(
            "The search index is rebuilding in the background ({}% done, {} of {} messages). Results from older messages may be incomplete until it finishes.",
            status.percent,
            format_count(status.indexed),
            format_count(status.total)
        )
    }))
}

fn session_link(session_id: &str, profile: Option<&str>) -> String {
    match profile.map(str::trim).filter(|name| !name.is_empty()) {
        Some(profile) => format!("@session:{profile}/{session_id}"),
        None => format!("@session:{session_id}"),
    }
}

fn session_meta_block(meta: &SessionMeta) -> Value {
    json!({
        "when": format_timestamp(meta.started_at),
        "source": meta.source,
        "model": meta.model,
        "title": meta.title.as_deref().map(redact_derived_text)
    })
}

#[derive(Clone, Copy)]
enum DiscoveryRelaxation<'a> {
    None,
    Relaxed(&'a str),
    /// Raw exact-AND search returned nothing; carries the original query on a retry.
    EarlyEmpty(Option<&'a str>),
}

fn discovery_relaxation(relaxed_from: Option<&str>, early_empty: bool) -> DiscoveryRelaxation<'_> {
    if early_empty {
        DiscoveryRelaxation::EarlyEmpty(relaxed_from)
    } else {
        relaxed_from.map_or(DiscoveryRelaxation::None, DiscoveryRelaxation::Relaxed)
    }
}

#[allow(clippy::too_many_arguments)]
fn discover_payload(
    query: &str,
    detail: &str,
    results: Vec<Value>,
    sessions_searched: usize,
    hidden: Option<Value>,
    link_hint: Option<&str>,
    relaxation: DiscoveryRelaxation<'_>,
    index_rebuild: Option<Value>,
) -> String {
    let count = results.len();
    let mut payload = json!({
        "success": true,
        "mode": "discover",
        "query": query,
        "detail": detail,
        "results": results,
        "count": count,
        "sessions_searched": sessions_searched
    });
    let relaxed_from = match relaxation {
        DiscoveryRelaxation::Relaxed(relaxed) | DiscoveryRelaxation::EarlyEmpty(Some(relaxed)) => {
            insert(&mut payload, "relaxed_from", json!(relaxed));
            Some(relaxed)
        }
        _ => None,
    };
    if matches!(relaxation, DiscoveryRelaxation::EarlyEmpty(_))
        || (count == 0 && hidden.is_none() && relaxed_from.is_none())
    {
        insert(
            &mut payload,
            "message",
            json!(
                "No matching sessions found. FTS5 ANDs all terms by default — broaden with OR (`alpha OR beta`), exact-match with quoted phrases, exclude with NOT, or prefix-match with `deploy*`."
            ),
        );
    } else if relaxed_from.is_some() {
        insert(
            &mut payload,
            "message",
            json!("No other session matched every term; showing sessions that match any term."),
        );
    }
    if let Some(hidden) = hidden {
        insert(&mut payload, "hidden_same_lineage", hidden);
    }
    if let Some(link_hint) = link_hint {
        insert(&mut payload, "link_hint", json!(link_hint));
    }
    if let Some(index_rebuild) = index_rebuild {
        insert(&mut payload, "index_rebuild", index_rebuild);
    }
    payload.to_string()
}

fn title_match_result(
    reader: &SessionReader,
    query: &str,
    current_lineage_root: Option<&str>,
    after: Option<f64>,
    before: Option<f64>,
    excluded_roots: &std::collections::HashSet<String>,
    link_profile: Option<&str>,
) -> Option<(String, Value)> {
    let title_query = query.trim().trim_matches(['`', '\'', '"']);
    if title_query.is_empty() {
        return None;
    }
    let session_id = reader.resolve_by_title(title_query)?;
    let lineage_root = reader.resolve_lineage(&session_id);
    if current_lineage_root == Some(lineage_root.as_str())
        && !reader.session_left_live_context(&session_id)
    {
        return None;
    }
    let metadata = reader
        .metadata(&session_id)
        .or_else(|| reader.metadata(&lineage_root));
    if metadata
        .as_ref()
        .is_some_and(|meta| meta.source_is_hidden())
    {
        return None;
    }
    if excluded_roots.contains(&session_id) || excluded_roots.contains(&lineage_root) {
        return None;
    }
    let started = metadata.as_ref().and_then(|meta| meta.started_at);
    if after.is_some() || before.is_some() {
        let started = started?;
        if after.is_some_and(|bound| started < bound)
            || before.is_some_and(|bound| started >= bound)
        {
            return None;
        }
    }
    let messages = reader.transcript(&session_id).unwrap_or_default();
    let anchor_id = messages.first().map(|message| message.id);
    let view = anchor_id.and_then(|anchor| {
        reader
            .anchored_view(&session_id, anchor, 5, 3, Some(&["user", "assistant"]))
            .ok()
    });
    let title = redact_derived_text(
        metadata
            .as_ref()
            .and_then(|meta| meta.title.as_deref())
            .unwrap_or(title_query),
    );
    let start_rows: Vec<&SessionMessage> =
        match view.as_ref().map(|view| view.bookend_start.as_slice()) {
            Some(rows) if !rows.is_empty() => rows.iter().collect(),
            _ => messages.iter().take(3).collect(),
        };
    let window_rows: Vec<&SessionMessage> = match view.as_ref().map(|view| view.window.as_slice()) {
        Some(rows) if !rows.is_empty() => rows.iter().collect(),
        _ => messages.iter().take(5).collect(),
    };
    let end_rows: Vec<&SessionMessage> = match view.as_ref().map(|view| view.bookend_end.as_slice())
    {
        Some(rows) if !rows.is_empty() => rows.iter().collect(),
        _ => {
            let mut tail: Vec<&SessionMessage> = messages.iter().rev().take(3).collect();
            tail.reverse();
            tail
        }
    };
    let shape_rows = |rows: &[&SessionMessage], anchor: Option<i64>, max: usize| -> Vec<Value> {
        rows.iter()
            .map(|message| {
                shape_message(message, anchor, Some(max), true, Some(ANCHOR_TOOL_ARGS_MAX))
            })
            .collect()
    };
    let bookend_start = shape_rows(&start_rows, None, BOOKEND_MAX_CHARS);
    let shaped_messages = shape_rows(&window_rows, anchor_id, WINDOW_MAX_CHARS);
    let bookend_end = shape_rows(&end_rows, None, BOOKEND_MAX_CHARS);
    let messages_before = view.as_ref().map(|view| view.before).unwrap_or(0);
    let messages_after = view
        .as_ref()
        .map(|view| view.after)
        .unwrap_or_else(|| messages.len().saturating_sub(5));
    let mut entry = json!({
        "session_id": session_id,
        "when": format_timestamp(started),
        "source": metadata.as_ref().and_then(|meta| meta.source.clone()).unwrap_or_else(|| "unknown".to_owned()),
        "model": metadata.as_ref().and_then(|meta| meta.model.clone()).unwrap_or_else(|| "unknown".to_owned()),
        "title": title,
        "matched_role": "session_title",
        "match_message_id": anchor_id,
        "snippet": format!("Session title matched: {title}"),
        "bookend_start": bookend_start,
        "messages": shaped_messages,
        "bookend_end": bookend_end,
        "messages_before": messages_before,
        "messages_after": messages_after,
        "detail": "full",
        "link": session_link(&session_id, link_profile)
    });
    if !lineage_root.is_empty() && lineage_root != session_id {
        insert(&mut entry, "parent_session_id", json!(lineage_root));
    }
    Some((lineage_root, entry))
}

const RECALL_TOOL_NAMES: [&str; 2] = ["session_search", "tool_search"];

fn json_or_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    }
}

fn is_recall_only_call(call: &Value) -> bool {
    let Some(function) = call.get("function").and_then(Value::as_object) else {
        return false;
    };
    let Some(name) = function.get("name").and_then(Value::as_str) else {
        return false;
    };
    if RECALL_TOOL_NAMES.contains(&name) {
        return true;
    }
    if name != "tool_call" {
        return false;
    }
    let Some(arguments) = function.get("arguments").and_then(json_or_value) else {
        return false;
    };
    let Some(nested) = arguments.get("calls").and_then(json_or_value) else {
        return false;
    };
    let Some(calls) = nested.as_array() else {
        return false;
    };
    !calls.is_empty()
        && calls.iter().all(|inner| {
            inner
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| RECALL_TOOL_NAMES.contains(&name))
        })
}

/// True for a text-less assistant row whose tool calls are only recall lookups: it holds
/// the query words because an earlier agent *searched* for them, not because it did work.
fn is_search_echo(reader: &SessionReader, hit: &MessageSearchHit) -> bool {
    if hit.role != "assistant" {
        return false;
    }
    let Ok(Some(row)) = reader.message(hit.message_id) else {
        return false;
    };
    if !row.content_text.trim().is_empty() {
        return false;
    }
    let Some(calls) = row.tool_calls.as_ref().and_then(Value::as_array) else {
        return false;
    };
    !calls.is_empty() && calls.iter().all(is_recall_only_call)
}

const PREVIEW_MAX_CHARS: usize = 60;

/// Upstream `_derived_preview` over the profile store's raw preview: shape to 60 chars,
/// drop a word cut at the crop boundary, then strictly redact.
fn derived_preview(raw: &str) -> String {
    let collapsed = raw.trim().replace(['\n', '\r'], " ");
    let collapsed = hermes_runtime::compaction::describe_skill_invocation(&collapsed, " \u{2014} ")
        .unwrap_or_else(|| {
            collapsed
                .split(hermes_runtime::compaction::SKILL_EXCERPT_JOINT)
                .next()
                .unwrap_or("")
                .to_owned()
        });
    let chars: Vec<char> = collapsed.chars().collect();
    let mut shaped = if chars.len() > PREVIEW_MAX_CHARS {
        let mut text: String = chars[..PREVIEW_MAX_CHARS].iter().collect();
        text.push_str("...");
        text
    } else {
        collapsed
    };
    if shaped.chars().count() == PREVIEW_MAX_CHARS + 3 && shaped.ends_with("...") {
        let prefix: String = shaped.chars().take(PREVIEW_MAX_CHARS).collect();
        let trimmed = prefix.trim_end_matches(|c: char| !c.is_whitespace());
        shaped = format!("{trimmed}...");
    }
    redact_derived_text(&shaped)
}

fn hydrate_hit(
    reader: &SessionReader,
    lineage_root: &str,
    hit: &MessageSearchHit,
    detail: &str,
    link_profile: Option<&str>,
) -> Option<Value> {
    let hit_sid = &hit.session_id;
    let msg_id = hit.message_id;
    let view = reader
        .anchored_view(hit_sid, msg_id, 5, 3, Some(&["user", "assistant"]))
        .ok()?;
    let full = detail == "full";
    let meta = reader
        .metadata(hit_sid)
        .or_else(|| reader.metadata(lineage_root));
    let anchor = view.window.iter().find(|message| message.id == msg_id);
    let started = meta
        .as_ref()
        .and_then(|meta| meta.started_at)
        .or(hit.session_started);
    let source = meta
        .as_ref()
        .and_then(|meta| meta.source.clone())
        .or_else(|| hit.source.clone());
    let model = meta
        .as_ref()
        .and_then(|meta| meta.model.clone())
        .or_else(|| hit.model.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    let title = meta
        .as_ref()
        .and_then(|meta| meta.title.as_deref())
        .map(redact_derived_text)
        .or_else(|| hit.title.as_deref().map(redact_derived_text));
    let snippet = derived_snippet(&hit.snippet, anchor);
    let bookend_start = if full {
        view.bookend_start
            .iter()
            .filter(|message| !is_compaction_summary(&message.content_text))
            .map(|message| {
                shape_message(
                    message,
                    None,
                    Some(BOOKEND_MAX_CHARS),
                    true,
                    Some(ANCHOR_TOOL_ARGS_MAX),
                )
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let messages = view
        .window
        .iter()
        .filter(|message| full || message.id == msg_id)
        .map(|message| {
            shape_message(
                message,
                Some(msg_id),
                Some(WINDOW_MAX_CHARS),
                true,
                Some(ANCHOR_TOOL_ARGS_MAX),
            )
        })
        .collect::<Vec<_>>();
    let bookend_end = if full {
        view.bookend_end
            .iter()
            .filter(|message| !is_compaction_summary(&message.content_text))
            .map(|message| {
                shape_message(
                    message,
                    None,
                    Some(BOOKEND_MAX_CHARS),
                    true,
                    Some(ANCHOR_TOOL_ARGS_MAX),
                )
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut entry = json!({
        "session_id": hit_sid,
        "when": format_timestamp(started),
        "source": source,
        "model": model,
        "title": title,
        "matched_role": hit.role,
        "match_message_id": msg_id,
        "snippet": snippet,
        "bookend_start": bookend_start,
        "messages": messages,
        "bookend_end": bookend_end,
        "messages_before": view.before,
        "messages_after": view.after,
        "detail": detail,
        "matches": hit.matches,
        "link": session_link(hit_sid, link_profile)
    });
    if lineage_root != hit_sid {
        insert(&mut entry, "parent_session_id", json!(lineage_root));
    }
    Some(entry)
}

fn is_compaction_summary(content: &str) -> bool {
    let trimmed = content.trim_start();
    trimmed.starts_with("[CONTEXT COMPACTION") || trimmed.starts_with("[CONTEXT SUMMARY]:")
}

fn shape_message(
    message: &SessionMessage,
    anchor_id: Option<i64>,
    max_content_len: Option<usize>,
    derived: bool,
    anchor_args_max: Option<usize>,
) -> Value {
    let mut content = message.content.clone();
    if let Value::String(text) = &mut content
        && text.contains('\x1b')
    {
        *text = strip_ansi(text);
    }
    if derived {
        content = redact_derived_value(&content);
    }
    let is_anchor = anchor_id == Some(message.id);
    let mut entry = Map::new();
    entry.insert("id".to_owned(), json!(message.id));
    entry.insert("role".to_owned(), json!(message.role));
    entry.insert("content".to_owned(), content.clone());
    entry.insert("timestamp".to_owned(), json!(message.timestamp));
    if let Some(name) = message.tool_name.as_deref().filter(|name| !name.is_empty()) {
        entry.insert("tool_name".to_owned(), json!(name));
    }
    if let Some(calls) = &message.tool_calls
        && calls.as_array().is_some_and(|calls| !calls.is_empty())
    {
        let mut calls = calls.clone();
        if derived {
            calls = redact_derived_value(&calls);
        }
        let cap = if is_anchor {
            anchor_args_max
        } else {
            Some(TOOL_ARGS_PREVIEW)
        };
        if let Some(cap) = cap {
            calls = slim_tool_calls(&calls, cap);
        }
        entry.insert("tool_calls".to_owned(), calls);
    }
    if let Some(id) = message.tool_call_id.as_deref().filter(|id| !id.is_empty()) {
        entry.insert("tool_call_id".to_owned(), json!(id));
    }
    if is_anchor {
        entry.insert("anchor".to_owned(), json!(true));
    }
    if let Some(max) = max_content_len
        && let Value::String(text) = &content
    {
        let length = text.chars().count();
        if length > max {
            let mut truncated: String = text.chars().take(max).collect();
            truncated.push('…');
            entry.insert("content".to_owned(), json!(truncated));
            entry.insert("content_truncated".to_owned(), json!(true));
            entry.insert("original_content_chars".to_owned(), json!(length));
        }
    }
    Value::Object(entry)
}

fn slim_tool_calls(calls: &Value, cap: usize) -> Value {
    let Value::Array(calls) = calls else {
        return calls.clone();
    };
    let slimmed = calls
        .iter()
        .map(|call| {
            let mut call = call.clone();
            if let Some(function) = call.get_mut("function").and_then(Value::as_object_mut)
                && let Some(arguments) = function.get("arguments").cloned()
            {
                let text = match &arguments {
                    Value::String(text) => text.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                if text.chars().count() > cap {
                    let mut cut: String = text.chars().take(cap).collect();
                    cut.push('…');
                    function.insert("arguments".to_owned(), json!(cut));
                } else if !arguments.is_string() {
                    function.insert("arguments".to_owned(), json!(text));
                }
            }
            call
        })
        .collect();
    Value::Array(slimmed)
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\x1b' {
            out.push(character);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{07}' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn redact_derived_text(text: &str) -> String {
    crate::redact::redact_derived_text(text)
}

fn redact_derived_value(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            if DATA_URL_RE.is_match(text) {
                json!(DATA_URL_PLACEHOLDER)
            } else {
                json!(redact_derived_text(text))
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_derived_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), redact_derived_value(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn extract_terms(snippet: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut rest = snippet;
    while let Some(start) = rest.find(">>>") {
        let after = &rest[start + 3..];
        let Some(end) = after.find("<<<") else {
            break;
        };
        let term = &after[..end];
        if !term.trim().is_empty() && !terms.iter().any(|existing| existing == term) {
            terms.push(term.to_owned());
        }
        rest = &after[end + 3..];
    }
    terms
}

fn fold_with_origin(text: &str) -> (String, Vec<usize>) {
    let chars: Vec<char> = text.chars().collect();
    let mut lowered = String::with_capacity(text.len());
    let mut origin = Vec::with_capacity(chars.len());
    for (index, character) in chars.iter().enumerate() {
        for folded in character.to_lowercase() {
            lowered.push(folded);
            origin.push(index);
        }
    }
    (lowered, origin)
}

fn first_term_position(text: &str, terms: &[String]) -> Option<usize> {
    let (lowered, origin) = fold_with_origin(text);
    let mut best: Option<usize> = None;
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let needle: String = term.chars().flat_map(char::to_lowercase).collect();
        if let Some(byte) = lowered.find(&needle) {
            let folded_start = lowered[..byte].chars().count();
            if let Some(&position) = origin.get(folded_start)
                && best.is_none_or(|current| position < current)
            {
                best = Some(position);
            }
        }
    }
    best
}

fn highlight_terms(window: &str, terms: &[String]) -> String {
    let chars: Vec<char> = window.chars().collect();
    let (lowered, origin) = fold_with_origin(window);
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for term in terms {
        if term.is_empty() {
            continue;
        }
        let needle: String = term.chars().flat_map(char::to_lowercase).collect();
        let mut from = 0;
        while from <= lowered.len() {
            let Some(offset) = lowered[from..].find(&needle) else {
                break;
            };
            let byte = from + offset;
            let folded_start = lowered[..byte].chars().count();
            let folded_end = folded_start + needle.chars().count();
            if folded_end > 0 && folded_end <= origin.len() {
                let start = origin[folded_start];
                let end = origin[folded_end - 1] + 1;
                if start < end {
                    ranges.push((start, end));
                }
            }
            from = byte + needle.len().max(1);
        }
    }
    if ranges.is_empty() {
        return window.to_owned();
    }
    ranges.sort_by_key(|range| (range.0, range.1));
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    let mut out = String::new();
    let mut cursor = 0;
    for (start, end) in merged {
        if start > cursor {
            out.extend(chars[cursor..start].iter());
        }
        out.push_str(">>>");
        out.extend(chars[start..end].iter());
        out.push_str("<<<");
        cursor = end;
    }
    if cursor < chars.len() {
        out.extend(chars[cursor..].iter());
    }
    out
}

fn derived_snippet(fts_snippet: &str, anchor: Option<&SessionMessage>) -> String {
    let Some(anchor) = anchor else {
        return String::new();
    };
    let terms = extract_terms(fts_snippet);
    let mut sources = vec![content_text(&redact_derived_value(&anchor.content))];
    if let Some(calls) = &anchor.tool_calls {
        let redacted = redact_derived_value(calls);
        sources.push(serde_json::to_string(&redacted).unwrap_or_default());
    }
    let probes: Vec<String> = if terms.is_empty() {
        let trimmed = fts_snippet.trim_matches(['.', ' ']);
        if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.chars().take(20).collect()]
        }
    } else {
        terms.clone()
    };
    let mut text = sources.first().cloned().unwrap_or_default();
    let mut position = None;
    for candidate in &sources {
        if probes.is_empty() {
            break;
        }
        if let Some(found) = first_term_position(candidate, &probes) {
            text = candidate.clone();
            position = Some(found);
            break;
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let pos = position.unwrap_or(0);
    let start = if position.is_some() {
        pos.saturating_sub(SNIPPET_BEFORE)
    } else {
        0
    };
    let end = position
        .map(|_| (pos + SNIPPET_AFTER).min(chars.len()))
        .unwrap_or_else(|| chars.len().min(SNIPPET_AFTER));
    let window: String = chars[start..end].iter().collect();
    let marked = if terms.is_empty() {
        window
    } else {
        highlight_terms(&window, &terms)
    };
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.push_str(&marked);
    if end < chars.len() {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    type SessionSeed<'a> = (
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        Option<&'a str>,
        f64,
    );

    fn seed(root: &Path, sessions: &[SessionSeed<'_>], messages: &[(&str, &str, Value)]) {
        let connection = Connection::open(root.join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (
                    sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL,
                    active INTEGER NOT NULL DEFAULT 1
                 );
                 CREATE TABLE session_metadata (
                    session_id TEXT PRIMARY KEY, title TEXT, source TEXT, parent_session_id TEXT,
                    end_reason TEXT, started_at REAL, ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0
                 );",
            )
            .unwrap();
        for (session, title, source, parent, end_reason, started) in sessions {
            connection
                .execute(
                    "INSERT INTO session_metadata(session_id, title, source, parent_session_id, end_reason, started_at, ended_at, message_count)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?6, 0)",
                    params![session, title, source, parent, end_reason, started],
                )
                .unwrap();
        }
        for (session, active, payload) in messages {
            connection
                .execute(
                    "INSERT INTO messages(session_id, payload, active) VALUES(?1, ?2, ?3)",
                    params![session, payload.to_string(), active],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE session_metadata SET message_count = message_count + ?2 WHERE session_id = ?1",
                    params![session, if *active == "1" { 1 } else { 0 }],
                )
                .unwrap();
        }
    }

    fn payload(role: &str, content: &str) -> Value {
        json!({"role": role, "content": content})
    }

    #[test]
    fn discovery_returns_ranked_sessions_with_hydration_bookends() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("s1", "title s1", "cli", None, None, 300.0),
                ("s2", "title s2", "cron", None, None, 900.0),
            ],
            &[
                ("s1", "1", payload("user", "opening note")),
                ("s1", "1", payload("user", "we discussed rust ownership")),
                (
                    "s1",
                    "1",
                    payload("assistant", "rust borrow rules explained"),
                ),
                ("s1", "1", payload("user", "closing resolution")),
                ("s2", "1", payload("user", "we discussed rust ownership")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({"query": "rust"}))).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["mode"], "discover");
        assert_eq!(result["count"], 2);
        assert_eq!(result["results"][0]["session_id"], "s1");
        assert_eq!(result["results"][0]["matched_role"], "user");
        assert!(
            result["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains(">>>rust<<<")
        );
        assert_eq!(result["results"][0]["detail"], "full");
        assert_eq!(result["results"][1]["detail"], "compact");
        assert_eq!(result["results"][1]["session_id"], "s2");
        assert!(result["results"][0]["bookend_start"].as_array().is_some());
        assert_eq!(result["results"][1]["bookend_start"], json!([]));
        assert_eq!(
            result["results"][1]["messages"].as_array().unwrap().len(),
            1
        );
        assert_eq!(result["results"][1]["messages"][0]["anchor"], true);
    }

    #[test]
    fn browse_lists_recent_sessions_and_read_returns_messages() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("s1", "title s1", "cli", None, None, 300.0),
                ("s2", "title s2", "cron", None, None, 900.0),
            ],
            &[("s1", "1", payload("user", "we discussed rust ownership"))],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({}))).unwrap();
        assert_eq!(result["mode"], "browse");
        assert_eq!(result["count"], 1);
        assert_eq!(result["sessions"][0]["session_id"], "s1");

        let read: Value = serde_json::from_str(&tool.invoke(&json!({"session_id": "s1"}))).unwrap();
        assert_eq!(read["success"], true);
        assert_eq!(read["mode"], "read");
        assert_eq!(read["message_count"], 1);
        assert_eq!(
            read["messages"][0]["content"],
            "we discussed rust ownership"
        );
    }

    #[test]
    fn missing_store_returns_empty_results() {
        let temporary = TempDir::new().unwrap();
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({"query": "rust"}))).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["count"], 0);
    }

    #[test]
    fn scroll_returns_anchored_window_and_nearest_snap() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[("s1", "title", "cli", None, None, 100.0)],
            &[
                ("s1", "1", payload("user", "one")),
                ("s1", "1", payload("user", "two")),
                ("s1", "1", payload("user", "three")),
                ("s1", "1", payload("user", "four")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let scrolled: Value = serde_json::from_str(
            &tool.invoke(&json!({"session_id": "s1", "around_message_id": 2, "window": 1})),
        )
        .unwrap();
        assert_eq!(scrolled["mode"], "scroll");
        assert_eq!(scrolled["around_message_id"], 2);
        assert_eq!(scrolled["messages_before"], 1);
        assert_eq!(scrolled["messages_after"], 1);
        let ids = scrolled["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["id"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(scrolled["messages"][1]["anchor"], true);

        let snapped: Value = serde_json::from_str(
            &tool.invoke(&json!({"session_id": "s1", "around_message_id": 99})),
        )
        .unwrap();
        assert_eq!(snapped["around_message_id"], 4);
        assert!(snapped["warning"].as_str().unwrap().contains("nearest"));
    }

    #[test]
    fn read_truncates_and_caps_large_messages() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT, started_at REAL, ended_at REAL);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata VALUES('s1','title','cli',5,5)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload) VALUES('s1', ?1)",
                [payload("assistant", &"x".repeat(80_000)).to_string()],
            )
            .unwrap();
        drop(connection);
        let tool = SessionSearch::new(temporary.path());
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"session_id": "s1"}))).unwrap();
        assert_eq!(result["truncated"], false);
        let message = &result["messages"][0];
        assert_eq!(message["content_truncated"], true);
        assert_eq!(message["original_content_chars"], 80_000);
        assert!(message["content"].as_str().unwrap().chars().count() <= 2001);
    }

    #[test]
    fn search_in_session_is_scoped_to_lineage_and_returns_one_hit_per_message() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("root", "Root", "cli", None, Some("compression"), 10.0),
                ("tip", "Tip", "cli", Some("root"), None, 20.0),
                ("other", "Other", "cli", None, None, 30.0),
            ],
            &[
                ("root", "1", payload("user", "cobalt manifest pinned at v9")),
                ("root", "1", payload("assistant", "cobalt manifest noted")),
                ("tip", "1", payload("user", "carry on cobalt")),
                ("other", "1", payload("user", "cobalt other session")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(
            &tool.invoke(&json!({"query": "cobalt", "session_id": "tip", "limit": 10})),
        )
        .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["mode"], "discover");
        assert_eq!(result["session_id"], "tip");
        assert_eq!(result["count"], 3);
        let ids = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["match_message_id"].as_i64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids.len(),
            ids.iter().collect::<std::collections::HashSet<_>>().len()
        );
        assert!(
            result["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["session_id"] != "other")
        );
        let tip_entry = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["session_id"] == "tip")
            .unwrap();
        assert_eq!(tip_entry["parent_session_id"], "root");
        let root_entry = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["session_id"] == "root")
            .unwrap();
        assert!(root_entry.get("parent_session_id").is_none());
    }

    #[test]
    fn current_lineage_live_context_is_hidden_and_reset_parent_surfaces() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("old", "Old", "telegram", None, Some("session_reset"), 10.0),
                ("current", "Current", "telegram", Some("old"), None, 20.0),
            ],
            &[
                (
                    "old",
                    "1",
                    payload("user", "remember the ibuprofen night dose"),
                ),
                ("current", "1", payload("user", "ibuprofen live note")),
            ],
        );
        let tool = SessionSearch::new(temporary.path()).with_current_session_id("current");
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "ibuprofen", "limit": 10})))
                .unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(result["results"][0]["session_id"], "old");
    }

    #[test]
    fn time_bounds_and_exclude_filter_discovery() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("june", "June", "cli", None, None, 1_781_452_800.0),
                ("august", "August", "cli", None, None, 1_786_320_000.0),
            ],
            &[
                ("june", "1", payload("user", "modpack notes")),
                ("august", "1", payload("user", "modpack notes")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value =
            serde_json::from_str(&tool.invoke(
                &json!({"query": "modpack", "after": "2026-06-01", "before": "2026-07-01"}),
            ))
            .unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(result["results"][0]["session_id"], "june");

        let invalid: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "modpack", "after": "not-a-date"})))
                .unwrap();
        assert_eq!(invalid["success"], false);
        assert!(
            invalid["error"]
                .as_str()
                .unwrap()
                .contains("invalid time bound")
        );

        let excluded: Value = serde_json::from_str(
            &tool.invoke(&json!({"query": "modpack", "exclude_session_ids": ["june"]})),
        )
        .unwrap();
        assert_eq!(excluded["count"], 1);
        assert_eq!(excluded["results"][0]["session_id"], "august");
    }

    #[test]
    fn timeout_caps_and_tool_calls_are_shaped() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[("s1", "title", "cli", None, None, 100.0)],
            &[
                (
                    "s1",
                    "assistant",
                    json!({"role": "assistant_tool_calls", "calls": [{"id": "c1", "name": "terminal", "arguments": {"command": "y".repeat(5000)}}]}),
                ),
                ("s1", "1", payload("user", "run it")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let scroll: Value = serde_json::from_str(
            &tool.invoke(&json!({"session_id": "s1", "around_message_id": 2})),
        )
        .unwrap();
        let neighbor = &scroll["messages"][0];
        assert_eq!(neighbor["role"], "assistant");
        assert!(
            neighbor["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                <= 201
        );
        assert_eq!(scroll["messages"][1]["anchor"], true);
    }
    #[test]
    fn full_detail_hydrates_every_hit_and_filters_compaction_summaries_from_bookends() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL, active INTEGER NOT NULL DEFAULT 1);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT, started_at REAL, ended_at REAL, message_count INTEGER NOT NULL DEFAULT 0);",
            )
            .unwrap();
        for session in ["s1", "s2"] {
            connection
                .execute(
                    "INSERT INTO session_metadata VALUES(?1, ?2, 'cli', 10, 10, 10)",
                    params![session, format!("title {session}")],
                )
                .unwrap();
            let rows = if session == "s1" {
                let mut rows = vec![
                    "[CONTEXT COMPACTION — REFERENCE ONLY] summary".to_owned(),
                    "opening goal for migration".to_owned(),
                ];
                for index in 0..8 {
                    rows.push(format!("opening padding {index}"));
                }
                rows.push("quartz anchor here".to_owned());
                for index in 0..8 {
                    rows.push(format!("closing padding {index}"));
                }
                rows.push("closing result".to_owned());
                rows
            } else {
                vec!["quartz secondary".to_owned(), "closing".to_owned()]
            };
            for content in rows {
                connection
                    .execute(
                        "INSERT INTO messages(session_id, payload) VALUES(?1, ?2)",
                        params![
                            session,
                            json!({"role": "user", "content": content}).to_string()
                        ],
                    )
                    .unwrap();
            }
        }
        drop(connection);
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(
            &tool.invoke(&json!({"query": "quartz", "detail": "full", "sort": "newest"})),
        )
        .unwrap();
        assert_eq!(result["count"], 2);
        for entry in result["results"].as_array().unwrap() {
            assert_eq!(entry["detail"], "full");
            for message in entry["bookend_start"]
                .as_array()
                .unwrap()
                .iter()
                .chain(entry["bookend_end"].as_array().unwrap())
            {
                assert!(
                    !message["content"]
                        .as_str()
                        .unwrap()
                        .contains("[CONTEXT COMPACTION")
                );
            }
        }
        let s1 = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["session_id"] == "s1")
            .unwrap();
        assert!(!s1["bookend_start"].as_array().unwrap().is_empty());
        assert!(!s1["bookend_end"].as_array().unwrap().is_empty());
        assert!(
            s1["bookend_start"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["content"] == "opening goal for migration")
        );
    }

    #[test]
    fn discovery_redacts_derived_secrets_but_read_stays_verbatim() {
        let temporary = TempDir::new().unwrap();
        let secret = format!("ghp_{}", "AbCdEfGhIjKlMnOpQrStUvWxYz123456");
        seed(
            temporary.path(),
            &[(
                "s1",
                &format!("Deploy credentials {secret}"),
                "cli",
                None,
                None,
                100.0,
            )],
            &[
                (
                    "s1",
                    "1",
                    payload("user", &format!("deployneedle token is {secret}")),
                ),
                ("s1", "1", payload("assistant", "deployed")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let discovered: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "deployneedle", "detail": "full"})))
                .unwrap();
        assert_eq!(discovered["count"], 1);
        assert!(!discovered.to_string().contains(&secret));
        assert!(
            discovered["results"][0]["snippet"]
                .as_str()
                .unwrap()
                .contains("deployneedle")
        );
        let read: Value = serde_json::from_str(&tool.invoke(&json!({"session_id": "s1"}))).unwrap();
        assert!(read.to_string().contains(&secret));
    }

    #[test]
    fn scroll_rejects_an_anchor_in_a_live_delegation_child_of_the_current_session() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("current", "Current", "cli", None, None, 100.0),
                (
                    "delegate",
                    "Delegate",
                    "delegate",
                    Some("current"),
                    None,
                    100.0,
                ),
            ],
            &[(
                "delegate",
                "1",
                payload("assistant", "live delegated result"),
            )],
        );
        let tool = SessionSearch::new(temporary.path()).with_current_session_id("current");
        let result: Value = serde_json::from_str(
            &tool.invoke(&json!({"session_id": "delegate", "around_message_id": 1})),
        )
        .unwrap();
        assert_eq!(result["success"], false);
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("current session")
        );
    }

    #[test]
    fn in_session_search_returns_only_compacted_rows_when_the_caller_is_current() {
        let temporary = TempDir::new().unwrap();
        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE messages (sequence INTEGER PRIMARY KEY, session_id TEXT NOT NULL, payload TEXT NOT NULL,
                    active INTEGER NOT NULL DEFAULT 1, compacted INTEGER NOT NULL DEFAULT 0, message_uid TEXT);
                 CREATE TABLE session_metadata (session_id TEXT PRIMARY KEY, title TEXT, source TEXT, started_at REAL, ended_at REAL);",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_metadata VALUES('s_cur','Current','cli',10,10)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload, active, compacted, message_uid) VALUES('s_cur', ?1, 0, 1, 'u1')",
                [payload("user", "the basalt relay token is zq-4471").to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(session_id, payload, active, compacted, message_uid) VALUES('s_cur', ?1, 1, 0, 'u2')",
                [payload("user", "basalt relay is live again").to_string()],
            )
            .unwrap();
        drop(connection);
        let tool = SessionSearch::new(temporary.path()).with_current_session_id("s_cur");
        let result: Value = serde_json::from_str(&tool.invoke(&json!({
            "query": "basalt relay", "session_id": "s_cur", "limit": 10
        })))
        .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["count"], 1);
        let entry = &result["results"][0];
        let anchor = entry["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["id"] == entry["match_message_id"])
            .unwrap();
        assert!(anchor["content"].as_str().unwrap().contains("zq-4471"));
    }

    #[test]
    fn title_match_discovery_hydrates_and_redacts_and_prefers_numbered_continuation() {
        let temporary = TempDir::new().unwrap();
        let secret = format!("ghp_{}", "AbCdEfGhIjKlMnOpQrStUvWxYz123456");
        let mut messages: Vec<(&str, &str, Value)> = Vec::new();
        messages.push((
            "s_runbook",
            "1",
            payload("user", &format!("release runbook starts with {secret}")),
        ));
        for index in 0..4 {
            messages.push((
                "s_runbook",
                "1",
                payload("assistant", &format!("step {index}")),
            ));
        }
        messages.push(("s_runbook", "1", payload("user", "closing summary")));
        seed(
            temporary.path(),
            &[
                ("s_runbook", "Release Runbook", "cli", None, None, 100.0),
                ("s_plain", "Modpack", "cli", None, None, 10.0),
                ("s_numbered", "Modpack #2", "cli", None, None, 20.0),
            ],
            &messages,
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(
            &tool.invoke(&json!({"query": "\"Release Runbook\"", "detail": "adaptive"})),
        )
        .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["count"], 1);
        let hit = &result["results"][0];
        assert_eq!(hit["matched_role"], "session_title");
        assert_eq!(hit["detail"], "full");
        assert_eq!(hit["title"], "Release Runbook");
        assert_eq!(hit["snippet"], "Session title matched: Release Runbook");
        assert_eq!(hit["messages"][0]["anchor"], true);
        assert!(!hit["bookend_start"].as_array().unwrap().is_empty());
        assert!(!result.to_string().contains(&secret));

        let numbered: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "Modpack"}))).unwrap();
        assert_eq!(numbered["count"], 1);
        assert_eq!(numbered["results"][0]["session_id"], "s_numbered");
        assert_eq!(numbered["results"][0]["matched_role"], "session_title");
    }

    #[test]
    fn own_live_rows_and_search_echo_relax_to_any_term_with_relaxed_from() {
        let temporary = TempDir::new().unwrap();
        let recall = json!({"role": "assistant", "content": "", "tool_calls": [{
            "id": "c1",
            "type": "function",
            "function": {"name": "session_search", "arguments": json!({"query": "neoforge spawning pipeline decision"}).to_string()}
        }]});
        let bridge_action = json!({"role": "assistant", "content": "", "tool_calls": [{
            "id": "a1",
            "type": "function",
            "function": {"name": "tool_call", "arguments": json!({"calls": [{
                "name": "write_file",
                "arguments": {"path": "notes.md", "content": "neoforge spawning pipeline decision"}
            }]}).to_string()}
        }]});
        seed(
            temporary.path(),
            &[
                ("s_old", "Old", "cli", None, None, 10.0),
                ("s_new", "New", "cli", None, None, 20.0),
                ("s_live", "Live", "cli", None, None, 30.0),
            ],
            &[
                (
                    "s_old",
                    "1",
                    payload("user", "we picked neoforge for the modpack"),
                ),
                (
                    "s_new",
                    "1",
                    payload("assistant", "mob spawning fix shipped"),
                ),
                (
                    "s_live",
                    "1",
                    payload("user", "recall the neoforge spawning pipeline decision"),
                ),
            ],
        );
        let tool = SessionSearch::new(temporary.path()).with_current_session_id("s_live");
        let result: Value = serde_json::from_str(&tool.invoke(&json!({
            "query": "neoforge spawning pipeline decision"
        })))
        .unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(
            result["relaxed_from"],
            "neoforge spawning pipeline decision"
        );
        assert_eq!(
            result["message"],
            "No other session matched every term; showing sessions that match any term."
        );
        let ids: Vec<&str> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["session_id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"s_old") || ids.contains(&"s_new"), "{ids:?}");
        assert!(!ids.contains(&"s_live"));

        let echo_session = format!("s_echo_{}", std::process::id());
        let action_session = format!("s_action_{}", std::process::id());
        let echo_tmp = TempDir::new().unwrap();
        seed(
            echo_tmp.path(),
            &[
                (
                    &action_session,
                    "Action",
                    "cli",
                    None,
                    Some("user_exit"),
                    10.0,
                ),
                (&echo_session, "Echo", "cli", None, Some("user_exit"), 20.0),
            ],
            &[
                (&action_session, "1", bridge_action),
                (&echo_session, "1", recall),
            ],
        );
        let isolated = SessionSearch::new(echo_tmp.path());
        let only_action: Value = serde_json::from_str(&isolated.invoke(&json!({
            "query": "neoforge spawning pipeline decision",
            "sort": "newest"
        })))
        .unwrap();
        let ids: Vec<&str> = only_action["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec![action_session.as_str()]);
    }

    #[test]
    fn hidden_predecessor_search_echo_is_not_disclosed_and_does_not_block_retry() {
        let temporary = TempDir::new().unwrap();
        let recall = json!({"role": "assistant_tool_calls", "calls": [{
            "id": "c1",
            "name": "session_search",
            "arguments": {"query": "xrneoforge xrspawning"}
        }]});
        seed(
            temporary.path(),
            &[
                ("s_past", "Past", "cli", None, Some("user_exit"), 10.0),
                (
                    "s_root",
                    "Root",
                    "telegram",
                    None,
                    Some("session_reset"),
                    20.0,
                ),
                ("s_lost", "Lost", "telegram", Some("s_root"), None, 30.0),
                ("s_cur", "Cur", "telegram", Some("s_lost"), None, 40.0),
            ],
            &[
                ("s_past", "1", payload("assistant", "xrneoforge")),
                ("s_lost", "1", recall),
            ],
        );
        let tool = SessionSearch::new(temporary.path()).with_current_session_id("s_cur");
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "xrneoforge xrspawning"}))).unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(result["results"][0]["session_id"], "s_past");
        assert!(result.get("hidden_same_lineage").is_none(), "{result}");
    }

    #[test]
    fn browse_preview_is_shaped_and_drops_a_key_cut_by_the_crop() {
        let temporary = TempDir::new().unwrap();
        let key = format!("AIza{}", "SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6");
        seed(
            temporary.path(),
            &[
                ("s_cut", "Cut", "cli", None, None, 10.0),
                ("s_dots", "Dots", "cli", None, None, 20.0),
            ],
            &[
                (
                    "s_cut",
                    "1",
                    payload("user", &format!("{} {key} is the key", "x".repeat(40))),
                ),
                ("s_dots", "1", payload("user", "wait...")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({}))).unwrap();
        let rows = result["results"].as_array().unwrap();
        let cut = rows
            .iter()
            .find(|row| row["session_id"] == "s_cut")
            .unwrap();
        let preview = cut["preview"].as_str().unwrap();
        assert!(!preview.contains(&key[..12]), "{preview}");
        assert!(preview.chars().count() <= 60, "{preview}");
        let dots = rows
            .iter()
            .find(|row| row["session_id"] == "s_dots")
            .unwrap();
        assert_eq!(dots["preview"], "wait...");
    }

    #[test]
    fn browse_preview_summarizes_skill_invocations_and_auto_load_scaffolds() {
        let temporary = TempDir::new().unwrap();
        let body = "skill body filler line.\n".repeat(80);
        let scaffold = format!(
            "[IMPORTANT: The user has invoked the \"work\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]\n\n{body}\n\nThe user has provided the following instruction alongside the skill invocation: fix the title leak\n\n[Runtime note: cwd=/tmp]"
        );
        let auto_load = format!(
            "[IMPORTANT: The \"ops\" skill is auto-loaded. Follow its instructions for this session.]\n\n{body}\n\nthen run them with the terminal tool using the absolute path.\n\ncheck   the\nlogs"
        );
        seed(
            temporary.path(),
            &[
                ("s_skill", "Skill", "cli", None, None, 20.0),
                ("s_auto", "Auto", "cli", None, None, 10.0),
            ],
            &[
                ("s_skill", "1", payload("user", &scaffold)),
                ("s_auto", "1", payload("user", &auto_load)),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(&tool.invoke(&json!({}))).unwrap();
        let rows = result["results"].as_array().unwrap();
        let skill = rows
            .iter()
            .find(|row| row["session_id"] == "s_skill")
            .unwrap();
        assert_eq!(skill["preview"], "/work \u{2014} fix the title leak");
        assert!(!skill["preview"].as_str().unwrap().contains("filler line"));
        let auto_row = rows
            .iter()
            .find(|row| row["session_id"] == "s_auto")
            .unwrap();
        assert_eq!(auto_row["preview"], "check the logs");
        assert!(
            !auto_row["preview"]
                .as_str()
                .unwrap()
                .contains("filler line")
        );
    }

    #[test]
    fn cross_profile_reads_use_profile_argument_or_embedded_link_and_respect_confinement() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let eva = root.join("profiles").join("eva");
        let cur = root.join("profiles").join("cur");
        std::fs::create_dir_all(&eva).unwrap();
        std::fs::create_dir_all(&cur).unwrap();
        for dir in [&eva, &cur] {
            std::fs::write(dir.join("config.yaml"), "{}\n").unwrap();
        }
        seed(
            &eva,
            &[("s_eva", "Eva", "cli", None, None, 10.0)],
            &[("s_eva", "1", payload("user", "eva own marker"))],
        );
        seed(
            &cur,
            &[("s_cur", "Cur", "cli", None, None, 10.0)],
            &[("s_cur", "1", payload("user", "cur own marker"))],
        );
        let root_tool = SessionSearch::new(root);
        let missing: Value =
            serde_json::from_str(&root_tool.invoke(&json!({"session_id": "s_eva"}))).unwrap();
        assert_eq!(missing["success"], false);
        assert!(
            missing["error"]
                .as_str()
                .unwrap()
                .contains("profile=<name>")
        );
        for arguments in [
            json!({"session_id": "s_eva", "profile": "eva"}),
            json!({"session_id": "eva/s_eva"}),
            json!({"session_id": "@session:eva/s_eva"}),
        ] {
            let read: Value = serde_json::from_str(&root_tool.invoke(&arguments)).unwrap();
            assert_eq!(read["success"], true, "{arguments}: {read}");
            assert_eq!(read["messages"][0]["content"], "eva own marker");
            assert_eq!(read["link"], "@session:eva/s_eva");
        }
        let bad: Value = serde_json::from_str(
            &root_tool.invoke(&json!({"session_id": "s_eva", "profile": "../x"})),
        )
        .unwrap();
        assert_eq!(bad["success"], false);
        assert!(bad["error"].as_str().unwrap().contains("profile '"));
        let absent: Value = serde_json::from_str(
            &root_tool.invoke(&json!({"session_id": "x", "profile": "ghost"})),
        )
        .unwrap();
        assert_eq!(absent["success"], false);
        assert!(absent["error"].as_str().unwrap().contains("does not exist"));

        let confined = SessionSearch::new(&cur).with_confined_cross_profile(true);
        let refused: Value = serde_json::from_str(
            &confined.invoke(&json!({"session_id": "s_eva", "profile": "eva"})),
        )
        .unwrap();
        assert_eq!(refused["success"], false);
        assert!(
            refused["error"]
                .as_str()
                .unwrap()
                .contains("default profile")
        );
        let own_missing: Value =
            serde_json::from_str(&confined.invoke(&json!({"session_id": "s_eva"}))).unwrap();
        assert_eq!(own_missing["success"], false);
        assert!(
            !own_missing["error"]
                .as_str()
                .unwrap()
                .contains("profile=<name>")
        );
        let own: Value =
            serde_json::from_str(&confined.invoke(&json!({"session_id": "cur/s_cur"}))).unwrap();
        assert_eq!(own["success"], true);
        assert_eq!(own["messages"][0]["content"], "cur own marker");
    }

    #[test]
    fn invoke_with_current_session_hides_live_rows_without_a_builder_override() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("current", "Current", "cli", None, None, 10.0),
                ("past", "Past", "cli", None, Some("user_exit"), 20.0),
            ],
            &[
                ("current", "1", payload("user", "zephyrwidgets live note")),
                ("past", "1", payload("user", "zephyrwidgets archived note")),
            ],
        );
        let tool = SessionSearch::new(temporary.path());
        let result: Value = serde_json::from_str(
            &tool.invoke_with_current_session(&json!({"query": "zephyrwidgets"}), Some("current")),
        )
        .unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(result["results"][0]["session_id"], "past");
    }

    #[tokio::test]
    async fn dispatcher_binds_the_scoped_session_into_session_search() {
        use crate::dispatcher::Tools;
        use crate::registry::Toolset;
        use hermes_contracts::{SessionId, ToolCall};
        use hermes_runtime::ToolDispatcher;

        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[
                ("current", "Current", "cli", None, None, 10.0),
                ("past", "Past", "cli", None, Some("user_exit"), 20.0),
            ],
            &[
                ("current", "1", payload("user", "zephyrwidgets live note")),
                ("past", "1", payload("user", "zephyrwidgets archived note")),
            ],
        );
        let mut tools = Tools::new(false, &[Toolset::SESSION_SEARCH], None, temporary.path());
        tools.scope_process_registry(&SessionId::try_from("current".to_owned()).unwrap());
        let raw = tools
            .invoke(
                &ToolCall {
                    id: "c".to_owned(),
                    name: "session_search".to_owned(),
                    arguments: json!({"query": "zephyrwidgets"}),
                },
                &[],
            )
            .await
            .unwrap();
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["count"], 1, "{result}");
        assert_eq!(result["results"][0]["session_id"], "past");

        let profile_result: Value = serde_json::from_str(
            &tools
                .invoke(
                    &ToolCall {
                        id: "p".to_owned(),
                        name: "session_search".to_owned(),
                        arguments: json!({"session_id": "changed-profile-test/s_current"}),
                    },
                    &[],
                )
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(profile_result["success"], false);
        assert!(
            profile_result["error"]
                .as_str()
                .is_some_and(|message| message.contains("profile '"))
        );
    }

    #[test]
    fn absolute_when_uses_upstream_local_format_and_unknown_fallback() {
        let expected = chrono::DateTime::from_timestamp(1_767_225_600, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%B %d, %Y at %I:%M %p")
            .to_string();
        assert_eq!(when(1_767_225_600.0), expected);
        assert!(expected.contains(" at "));
        assert_eq!(when(0.0), "unknown");
        assert_eq!(format_timestamp(None), "unknown");
    }

    #[test]
    fn discovery_reports_deferred_index_rebuild_progress() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[("past", "Past", "cli", None, Some("user_exit"), 20.0)],
            &[("past", "1", payload("user", "zephyrwidgets archived note"))],
        );
        let tool = SessionSearch::new(temporary.path());
        let plain: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "zephyrwidgets"}))).unwrap();
        assert!(plain.get("index_rebuild").is_none(), "{plain}");

        let connection = Connection::open(temporary.path().join("sessions.sqlite3")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT);
                 INSERT INTO state_meta(key, value) VALUES
                    ('fts_rebuild_high_water', '2000'),
                    ('fts_rebuild_progress', '500');",
            )
            .unwrap();
        drop(connection);
        let rebuilt: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "zephyrwidgets"}))).unwrap();
        assert_eq!(rebuilt["index_rebuild"]["percent"], 25, "{rebuilt}");
        assert_eq!(
            rebuilt["index_rebuild"]["note"],
            "The search index is rebuilding in the background (25% done, 500 of 2,000 messages). Results from older messages may be incomplete until it finishes."
        );
    }

    #[test]
    fn injected_rebuild_status_provider_is_the_background_worker_seam() {
        let temporary = TempDir::new().unwrap();
        seed(
            temporary.path(),
            &[("past", "Past", "cli", None, Some("user_exit"), 20.0)],
            &[("past", "1", payload("user", "zephyrwidgets archived note"))],
        );
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&calls);
        let tool = SessionSearch::new(temporary.path()).with_rebuild_status_provider(
            std::sync::Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(hermes_sqlite::RebuildStatus {
                    total: 10,
                    indexed: 2,
                    percent: 20,
                })
            }),
        );
        let result: Value =
            serde_json::from_str(&tool.invoke(&json!({"query": "zephyrwidgets"}))).unwrap();
        assert_eq!(result["index_rebuild"]["percent"], 20, "{result}");
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst) > 0);

        let quiet = SessionSearch::new(temporary.path())
            .with_rebuild_status_provider(std::sync::Arc::new(|| None));
        let result: Value =
            serde_json::from_str(&quiet.invoke(&json!({"query": "zephyrwidgets"}))).unwrap();
        assert!(result.get("index_rebuild").is_none(), "{result}");
    }
}
