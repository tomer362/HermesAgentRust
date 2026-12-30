//! Foreign coding-agent session discovery, parsing and import (bounded port of
//! `hermes_cli/foreign_sessions.py` and `hermes_cli/foreign_sessions_browser.py`).
//!
//! Both the CLI picker/importer and the RPC `session.foreign.*` browser read the
//! same Claude Code / Codex CLI JSONL logs through this module. Foreign files
//! are read-only; only `import_foreign_browser_session` writes (through
//! [`crate::seed_session`]) and records provenance in `session_metadata.origin_json`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_contracts::{Message, SessionId};
use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{SeedSession, seed_session};

pub const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_PREVIEW_MESSAGES: usize = 40;
pub const MAX_PREVIEW_CONTENT_CHARS: usize = 8000;
pub const MAX_TITLE_CHARS: usize = 180;
const TITLE_GUESS_CHARS: usize = 120;
const EXCERPT_CHARS: usize = 200;
const TITLE_MAX: usize = 60;

const SOURCE_LABELS: [(&str, &str); 2] = [("claude", "Claude Code"), ("codex", "Codex CLI")];
const SOURCE_DB_NAMES: [(&str, &str); 2] = [("claude", "claude-code"), ("codex", "codex-cli")];

/// Errors mirroring the browser's two wire classes: invalid input (`ValueError`,
/// mapped to `-32602`) and filesystem/unreadable-store failures (`OSError`,
/// mapped to `-32000`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForeignError {
    Invalid(String),
    Io(String),
}

impl std::fmt::Display for ForeignError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ForeignError {}

/// Normalize a user-supplied source spelling (`claude`, `@codex`, `" Claude "`) to the canonical
/// `claude` / `codex` key, mirroring upstream's `source.strip().lower().lstrip("@")`.
pub fn normalize_source(raw: &str) -> Option<&'static str> {
    match raw
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches('@')
        .trim()
    {
        "claude" | "claude-code" => Some("claude"),
        "codex" | "codex-cli" => Some("codex"),
        _ => None,
    }
}

pub fn source_label(source: &str) -> &'static str {
    SOURCE_LABELS
        .iter()
        .find_map(|(name, label)| (*name == source).then_some(*label))
        .unwrap_or("Foreign session")
}

pub fn source_db_name(source: &str) -> &'static str {
    SOURCE_DB_NAMES
        .iter()
        .find_map(|(name, db)| (*name == source).then_some(*db))
        .unwrap_or("foreign")
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn truncate_chars_or_ellipsis(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(max.saturating_sub(1)).collect();
    truncated.push('\u{2026}');
    truncated
}

/// One normalized user/assistant turn parsed from a foreign log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignTurn {
    pub role: String,
    pub content: String,
}

impl ForeignTurn {
    pub fn to_message(&self) -> Message {
        if self.role == "assistant" {
            Message::Assistant {
                content: self.content.clone(),
                reasoning: Vec::new(),
            }
        } else {
            Message::User {
                content: self.content.clone(),
            }
        }
    }
}

/// Parsed turn list plus the metadata the browser displays.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedForeignSession {
    pub turns: Vec<ForeignTurn>,
    pub cwd: Option<String>,
    pub title_guess: Option<String>,
    pub session_id: Option<String>,
}

/// One discoverable foreign log (the browser keeps paths server-side behind a handle).
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignSession {
    pub source: String,
    pub path: PathBuf,
    pub mtime: f64,
    pub cwd: Option<String>,
    pub title_guess: Option<String>,
    pub turn_count: usize,
    pub session_id: Option<String>,
}

impl ForeignSession {
    pub fn label(&self) -> String {
        let title = self
            .title_guess
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| {
                self.path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .unwrap_or("")
            });
        format!(
            "[{}] {}",
            source_label(&self.source),
            truncate_chars_or_ellipsis(title, TITLE_MAX)
        )
    }
}

/// Explicit roots for tests/embedders; absent roots resolve from the tool's
/// environment variable (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`) or home default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForeignRoots {
    pub claude: Option<PathBuf>,
    pub codex: Option<PathBuf>,
}

impl ForeignRoots {
    /// Explicit roots resolved from the tools' relocation variables (`CLAUDE_CONFIG_DIR` /
    /// `CODEX_HOME`), with the same `expanduser` and blank-is-unset rules as `_default_root`.
    /// Unset variables stay `None` so discovery resolves the home default at walk time.
    pub fn from_env() -> Self {
        Self {
            claude: env_root("claude"),
            codex: env_root("codex"),
        }
    }
}

fn env_root(source: &str) -> Option<PathBuf> {
    let (env_var, env_subdir) = match source {
        "claude" => ("CLAUDE_CONFIG_DIR", "projects"),
        "codex" => ("CODEX_HOME", "sessions"),
        _ => return None,
    };
    std::env::var(env_var)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(|value| expand_tilde(&value).join(env_subdir))
}

fn wrapper_tags() -> &'static Regex {
    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    WRAPPER.get_or_init(|| {
        Regex::new(
            r"(?i)^<(?:user_instructions|environment_context|recommended_plugins|skills_instructions|permissions[_-]instructions|turn_context|command-name|command-message|local-command-stdout|system-reminder)\b",
        )
        .expect("wrapper tag pattern is valid")
    })
}

fn my_request_marker() -> &'static Regex {
    static MARKER: OnceLock<Regex> = OnceLock::new();
    MARKER.get_or_init(|| {
        Regex::new(r"(?im)^#{1,6}\s*My request:\s*$").expect("my-request marker is valid")
    })
}

/// Parsed JSON objects, silently skipping unparseable lines (and a UTF-8 BOM on the first line).
pub fn read_json_lines(path: &Path) -> Vec<Value> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .map(|line| line.trim().trim_start_matches('\u{feff}'))
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect()
}

/// Python truthiness for JSON values (upstream checks `if obj.get("isSidechain") or ...`).
fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Plain text of one content block; tool results, reasoning and unknown types yield nothing.
fn block_text(block: &Value) -> String {
    match block {
        Value::String(text) => text.clone(),
        Value::Object(map) => match map.get("type").and_then(Value::as_str) {
            Some("text" | "input_text" | "output_text") => map
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Some("tool_use") => format!(
                "[ran tool: {}]",
                map.get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("tool")
            ),
            Some("image") => "[image]".to_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// Flatten a message `content` (string or block list) to plain text.
fn flatten_blocks(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|block| block_text(block).trim().to_owned())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// Normalize one message dict into a `(role, text)` turn, or `None` when it is not importable.
fn message_turn(message: &Value) -> Option<(&'static str, String)> {
    let role = message.get("role").and_then(Value::as_str)?;
    let role = match role {
        "user" => "user",
        "assistant" => "assistant",
        _ => return None,
    };
    let text = flatten_blocks(message.get("content"));
    if text.trim().is_empty() {
        return None;
    }
    if role == "user" && wrapper_tags().is_match(text.trim_start()) {
        return None;
    }
    Some((role, text))
}

/// Merge consecutive same-role turns and guarantee strict alternation. A leading assistant turn
/// gets a minimal user stub so the first message is always `user`.
fn merge_turns(raw: Vec<(&'static str, String)>) -> Vec<ForeignTurn> {
    let mut merged: Vec<(&'static str, String)> = Vec::new();
    for (role, text) in raw {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if let Some((last_role, last_text)) = merged.last_mut()
            && *last_role == role
        {
            last_text.push_str("\n\n");
            last_text.push_str(text);
            continue;
        }
        merged.push((role, text.to_owned()));
    }
    if merged.first().is_some_and(|(role, _)| *role == "assistant") {
        merged.insert(
            0,
            (
                "user",
                "(imported conversation begins with an assistant reply)".to_owned(),
            ),
        );
    }
    merged
        .into_iter()
        .map(|(role, content)| ForeignTurn {
            role: role.to_owned(),
            content,
        })
        .collect()
}

/// First user line, used for the imported title and the legacy title guess.
fn first_user_line(raw: &[(&str, String)]) -> Option<String> {
    raw.iter()
        .find(|(role, text)| *role == "user" && !text.trim().is_empty())
        .map(|(_, text)| {
            text.trim()
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
}

/// Parse one Claude Code JSONL log into normalized turns + metadata.
pub fn parse_claude_session(path: &Path) -> ParsedForeignSession {
    let mut raw_turns = Vec::new();
    let mut cwd = None;
    let mut session_id = None;
    let mut summary = None;
    for object in read_json_lines(path) {
        match object.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(text) = object.get("summary").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    summary = Some(text.trim().to_owned());
                }
            }
            Some("user" | "assistant")
                if !json_truthy(object.get("isSidechain"))
                    && !json_truthy(object.get("isMeta")) =>
            {
                if cwd.is_none() {
                    cwd = object.get("cwd").and_then(Value::as_str).map(str::to_owned);
                }
                if session_id.is_none() {
                    session_id = object
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if let Some(message) = object.get("message")
                    && let Some(turn) = message_turn(message)
                {
                    raw_turns.push(turn);
                }
            }
            _ => {}
        }
    }
    let title_guess = summary.or_else(|| {
        first_user_line(&raw_turns).map(|line| truncate_chars(&line, TITLE_GUESS_CHARS))
    });
    ParsedForeignSession {
        turns: merge_turns(raw_turns),
        cwd,
        title_guess,
        session_id,
    }
}

/// Parse one Codex CLI rollout JSONL into normalized turns + metadata.
pub fn parse_codex_session(path: &Path) -> ParsedForeignSession {
    let mut raw_turns = Vec::new();
    let mut cwd = None;
    let mut session_id = None;
    for object in read_json_lines(path) {
        let Some(payload) = object.get("payload").filter(|value| value.is_object()) else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(value) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(value.to_owned());
                }
                if let Some(value) = payload
                    .get("session_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                {
                    session_id = Some(value.to_owned());
                }
            }
            Some("response_item") => match payload.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(turn) = message_turn(payload) {
                        raw_turns.push(turn);
                    }
                }
                Some("custom_tool_call" | "function_call" | "local_shell_call") => {
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .or_else(|| {
                            payload
                                .get("tool")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|name| !name.is_empty())
                        })
                        .unwrap_or("tool");
                    raw_turns.push(("assistant", format!("[ran tool: {name}]")));
                }
                _ => {}
            },
            _ => {}
        }
    }
    let title_guess =
        first_user_line(&raw_turns).map(|line| truncate_chars(&line, TITLE_GUESS_CHARS));
    ParsedForeignSession {
        turns: merge_turns(raw_turns),
        cwd,
        title_guess,
        session_id,
    }
}

pub fn parse_foreign_session(source: &str, path: &Path) -> ParsedForeignSession {
    match normalize_source(source) {
        Some("codex") => parse_codex_session(path),
        _ => parse_claude_session(path),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Python `Path.expanduser` for a leading `~` / `~/`.
fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(value));
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

/// Default session store for a source, honoring the tool's own relocation variable.
fn default_root(source: &str) -> Option<PathBuf> {
    let parts = match source {
        "claude" => (".claude", "projects"),
        "codex" => (".codex", "sessions"),
        _ => return None,
    };
    if let Some(override_root) = env_root(source) {
        return Some(override_root);
    }
    home_dir().map(|home| home.join(parts.0).join(parts.1))
}

/// Candidate paths: claude `*/*.jsonl` (one directory level, top-level files skipped), codex
/// `rollout-*.jsonl` anywhere below the root. Directory symlinks are not descended (a link could
/// escape the root or loop); symlinked files are left to `walk_foreign_files`' containment check.
fn collect_files(dir: &Path, source: &str, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let kind = metadata.file_type();
        if kind.is_dir() {
            if source == "codex" || depth == 0 {
                collect_files(&path, source, depth + 1, out);
            }
            continue;
        }
        if kind.is_symlink() {
            // Only a symlink to a regular file is a candidate; a symlinked directory (or a
            // dangling link) is not descended or read here.
            if !fs::metadata(&path).is_ok_and(|target| target.is_file()) {
                continue;
            }
        } else if !kind.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let matches = match source {
            "codex" => name.starts_with("rollout-") && name.ends_with(".jsonl"),
            _ => depth == 1 && name.ends_with(".jsonl"),
        };
        if matches {
            out.push(path);
        }
    }
}

fn root_for(source: &str, roots: &ForeignRoots) -> Option<PathBuf> {
    let explicit = match source {
        "claude" => roots.claude.clone(),
        "codex" => roots.codex.clone(),
        _ => None,
    };
    explicit.or_else(|| default_root(source))
}

/// Regular log files of `source` under `root` (default: the env-aware store), newest first.
/// Symlinks are followed, but only files that resolve inside the canonical root are kept, and the
/// resolved paths are returned (upstream `_walk`).
pub fn walk_foreign_files(source: &str, root: Option<&Path>) -> Vec<(PathBuf, SystemTime)> {
    let Some(root) = root.map(Path::to_path_buf).or_else(|| default_root(source)) else {
        return Vec::new();
    };
    let Ok(root) = fs::canonicalize(&root) else {
        return Vec::new();
    };
    if !root.is_dir() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    collect_files(&root, source, 0, &mut candidates);
    let mut found = Vec::new();
    for path in candidates {
        let Ok(resolved) = fs::canonicalize(&path) else {
            continue;
        };
        let Ok(metadata) = fs::metadata(&resolved) else {
            continue;
        };
        if resolved.starts_with(&root)
            && metadata.is_file()
            && let Ok(modified) = metadata.modified()
        {
            found.push((resolved, modified));
        }
    }
    found.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    found
}

fn system_time_secs(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

/// All foreign sessions across the selected source(s), newest first (CLI picker helper).
pub fn gather_foreign_sessions(
    source: Option<&str>,
    roots: &ForeignRoots,
    limit: usize,
) -> Vec<ForeignSession> {
    let mut sessions = Vec::new();
    for name in ["claude", "codex"] {
        if source.is_some_and(|wanted| wanted != name) {
            continue;
        }
        let root = root_for(name, roots);
        for (path, modified) in walk_foreign_files(name, root.as_deref()) {
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.len() > MAX_LOG_BYTES {
                continue;
            }
            let parsed = parse_foreign_session(name, &path);
            if parsed.turns.is_empty() {
                continue;
            }
            sessions.push(ForeignSession {
                source: name.to_owned(),
                path,
                mtime: system_time_secs(modified),
                cwd: parsed.cwd,
                title_guess: parsed.title_guess,
                turn_count: parsed.turns.len(),
                session_id: parsed.session_id,
            });
        }
    }
    sessions.sort_by(|left, right| {
        right
            .mtime
            .partial_cmp(&left.mtime)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.path.cmp(&right.path))
    });
    if limit > 0 {
        sessions.truncate(limit);
    }
    sessions
}

#[derive(Clone, Debug)]
struct Candidate {
    mtime: f64,
    handle: String,
    source: &'static str,
    path: PathBuf,
    size: u64,
}

fn handler_for(source: &str, path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{source}:{}", path.to_string_lossy()).as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn candidates(source: Option<&str>, roots: &ForeignRoots) -> Result<Vec<Candidate>, ForeignError> {
    if let Some(source) = source
        && !matches!(source, "claude" | "codex")
    {
        return Err(ForeignError::Invalid("Unknown session source".to_owned()));
    }
    let mut rows = Vec::new();
    for name in ["claude", "codex"] {
        if source.is_some_and(|wanted| wanted != name) {
            continue;
        }
        let root = root_for(name, roots);
        for (path, modified) in walk_foreign_files(name, root.as_deref()) {
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            rows.push(Candidate {
                mtime: system_time_secs(modified),
                handle: handler_for(name, &path),
                source: name,
                path,
                size: metadata.len(),
            });
        }
    }
    rows.sort_by(|left, right| {
        right
            .mtime
            .partial_cmp(&left.mtime)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| right.handle.cmp(&left.handle))
    });
    Ok(rows)
}

fn parse_candidate(candidate: &Candidate) -> Result<ParsedForeignSession, ForeignError> {
    if candidate.size > MAX_LOG_BYTES {
        return Err(ForeignError::Invalid(
            "This log exceeds the 32 MB preview and import limit".to_owned(),
        ));
    }
    let parsed = parse_foreign_session(candidate.source, &candidate.path);
    if parsed.turns.is_empty() {
        return Err(ForeignError::Invalid(
            "This session has no readable conversation messages".to_owned(),
        ));
    }
    Ok(parsed)
}

fn resolve_candidate(
    handle: &str,
    roots: &ForeignRoots,
) -> Result<(Candidate, ParsedForeignSession), ForeignError> {
    if handle.chars().count() != 64 {
        return Err(ForeignError::Invalid(
            "Unknown session. Refresh the list and try again".to_owned(),
        ));
    }
    for candidate in candidates(None, roots)? {
        if candidate.handle == handle {
            let parsed = parse_candidate(&candidate)?;
            return Ok((candidate, parsed));
        }
    }
    Err(ForeignError::Invalid(
        "Session no longer available. Refresh the list and try again".to_owned(),
    ))
}

/// `_display_title`: Codex attachment envelopes put the actual request after a
/// file listing, so the browser's title skips that header.
pub fn display_title(parsed: &ParsedForeignSession, source: &str) -> String {
    let first_user = parsed
        .turns
        .iter()
        .find(|turn| turn.role == "user")
        .map(|turn| turn.content.as_str())
        .unwrap_or("");
    let request: Vec<&str> = my_request_marker().split(first_user).collect();
    let title = if request.len() > 1 && request.last().is_some_and(|tail| !tail.trim().is_empty()) {
        request
            .last()
            .and_then(|tail| tail.trim().lines().next())
            .unwrap_or("")
    } else {
        parsed.title_guess.as_deref().unwrap_or("")
    };
    let title = if title.trim().is_empty() {
        source_label(source)
    } else {
        title
    };
    let stripped = title.trim_start_matches(['#', ' ']);
    truncate_chars(stripped, MAX_TITLE_CHARS)
}

/// Host name for the browser page (`socket.gethostname`).
pub fn hostname() -> String {
    if let Ok(name) = std::env::var("HOSTNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_owned();
    }
    if let Ok(name) = std::env::var("COMPUTERNAME")
        && !name.trim().is_empty()
    {
        return name.trim().to_owned();
    }
    for path in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
        if let Ok(text) = fs::read_to_string(path) {
            let name = text.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    "localhost".to_owned()
}

fn find_foreign_import_in_profile(
    profile_root: &Path,
    tool: &str,
    path: &str,
    foreign_session_id: Option<&str>,
) -> Result<Option<String>, ForeignError> {
    let db_path = profile_root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(None);
    }
    let connection =
        crate::connect_existing(&db_path).map_err(|error| ForeignError::Io(error.to_string()))?;
    let has_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return Ok(None);
    }
    let mut statement = connection
        .prepare(
            "SELECT session_id, origin_json FROM session_metadata \
             WHERE source = ?1 AND origin_json IS NOT NULL",
        )
        .map_err(|error| ForeignError::Io(error.to_string()))?;
    let rows = statement
        .query_map([tool], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| ForeignError::Io(error.to_string()))?;
    for row in rows.flatten() {
        let (session_id, raw) = row;
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(imported) = value.get("imported_from").and_then(Value::as_object) else {
            continue;
        };
        if imported.get("tool").and_then(Value::as_str) != Some(tool) {
            continue;
        }
        let matches = match foreign_session_id {
            Some(foreign_id) => {
                imported.get("foreign_session_id").and_then(Value::as_str) == Some(foreign_id)
            }
            None => imported.get("path").and_then(Value::as_str) == Some(path),
        };
        if matches {
            return Ok(Some(session_id));
        }
    }
    Ok(None)
}

/// One browser page (`list_foreign_sessions`). `offset`/`limit` are validated by the
/// caller or function; invalid pages answer `ForeignError::Invalid`.
pub fn list_foreign_sessions(
    source: Option<&str>,
    offset: i64,
    limit: i64,
    roots: &ForeignRoots,
) -> Result<Value, ForeignError> {
    if offset < 0 || !(1..=50).contains(&limit) {
        return Err(ForeignError::Invalid("Invalid session page".to_owned()));
    }
    let candidates = candidates(source, roots)?;
    let offset = offset as usize;
    let limit = limit as usize;
    let page = candidates.iter().skip(offset).take(limit);
    let mut sessions = Vec::new();
    let mut unreadable = 0_usize;
    for candidate in page {
        let parsed = match parse_candidate(candidate) {
            Ok(parsed) => parsed,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        let excerpt = parsed
            .turns
            .first()
            .map(|turn| truncate_chars(&turn.content, EXCERPT_CHARS))
            .unwrap_or_default();
        sessions.push(json!({
            "id": candidate.handle,
            "source": candidate.source,
            "label": source_label(candidate.source),
            "title": display_title(&parsed, candidate.source),
            "cwd": parsed.cwd,
            "mtime": candidate.mtime,
            "turn_count": parsed.turns.len(),
            "excerpt": excerpt,
        }));
    }
    let next_offset = offset + limit;
    Ok(json!({
        "sessions": sessions,
        "next_offset": if next_offset < candidates.len() { Some(next_offset) } else { None },
        "host": hostname(),
        "unreadable": unreadable,
    }))
}

/// Bounded preview (`preview_foreign_session`): last 40 turns / 8000 chars each,
/// plus `already_imported` when this profile already imported the origin.
pub fn preview_foreign_session(
    profile_root: &Path,
    handle: Option<&str>,
    roots: &ForeignRoots,
) -> Result<Value, ForeignError> {
    let handle = handle.unwrap_or("");
    let (candidate, parsed) = resolve_candidate(handle, roots)?;
    let tool = source_db_name(candidate.source);
    let path_string = candidate.path.to_string_lossy().into_owned();
    let existing = find_foreign_import_in_profile(
        profile_root,
        tool,
        &path_string,
        parsed.session_id.as_deref(),
    )?;
    let total = parsed.turns.len();
    let tail = if total > MAX_PREVIEW_MESSAGES {
        &parsed.turns[total - MAX_PREVIEW_MESSAGES..]
    } else {
        &parsed.turns[..]
    };
    let truncated = total > MAX_PREVIEW_MESSAGES
        || tail
            .iter()
            .any(|turn| turn.content.chars().count() > MAX_PREVIEW_CONTENT_CHARS);
    let messages: Vec<Value> = tail
        .iter()
        .map(|turn| {
            json!({
                "role": turn.role,
                "content": truncate_chars(&turn.content, MAX_PREVIEW_CONTENT_CHARS),
            })
        })
        .collect();
    Ok(json!({
        "messages": messages,
        "total": total,
        "truncated": truncated,
        "already_imported": existing,
        "cwd": parsed.cwd,
    }))
}

fn title_exists_in_profile(profile_root: &Path, title: &str) -> Result<bool, ForeignError> {
    let db_path = profile_root.join("sessions.sqlite3");
    if !db_path.is_file() {
        return Ok(false);
    }
    let connection =
        crate::connect_existing(&db_path).map_err(|error| ForeignError::Io(error.to_string()))?;
    let has_table: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_metadata')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return Ok(false);
    }
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE title = ?1)",
            [title],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| ForeignError::Io(error.to_string()))
}

/// Import one foreign browser session into this profile (`import_browser_session`).
/// Idempotent per origin (tool + foreign session id, else tool + path).
pub async fn import_foreign_browser_session(
    profile_root: &Path,
    handle: Option<&str>,
    roots: &ForeignRoots,
    profile_name: Option<&str>,
) -> Result<Value, ForeignError> {
    static IMPORT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = IMPORT_LOCK.lock().await;
    let handle = handle.unwrap_or("");
    let (candidate, parsed) = resolve_candidate(handle, roots)?;
    let tool = source_db_name(candidate.source);
    let path_string = candidate.path.to_string_lossy().into_owned();
    if let Some(existing) = find_foreign_import_in_profile(
        profile_root,
        tool,
        &path_string,
        parsed.session_id.as_deref(),
    )? {
        return Ok(json!({"session_id": existing, "already_imported": true}));
    }
    let base_title = display_title(&parsed, candidate.source);
    let cwd = parsed.cwd.filter(|cwd| Path::new(cwd).is_dir());
    let messages: Vec<Message> = parsed.turns.iter().map(ForeignTurn::to_message).collect();
    let origin = Map::from_iter([(
        "imported_from".to_owned(),
        json!({
            "tool": tool,
            "path": path_string,
            "foreign_session_id": parsed.session_id,
        }),
    )]);
    let id = SessionId::new_interactive();
    // Titles are globally unique in a profile. Upstream appends the last 12 characters of the
    // minted session id instead of dropping the imported title on a collision.
    let title = if title_exists_in_profile(profile_root, &base_title)? {
        let suffix: String = id
            .as_str()
            .chars()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{base_title} ({suffix})")
    } else {
        base_title
    };
    seed_session(
        profile_root.to_path_buf(),
        SeedSession {
            id: id.clone(),
            source: tool.to_owned(),
            cwd,
            title: Some(title),
            model: None,
            provider: None,
            parent_session_id: None,
            system_prompt: None,
            messages,
            origin_json: Some(Value::Object(origin).to_string()),
            profile_name: profile_name.map(str::to_owned),
        },
    )
    .await
    .map_err(|error| ForeignError::Io(error.to_string()))?;
    Ok(json!({"session_id": id.to_string(), "already_imported": false}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_matches_one_directory_level_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("proj/deeper")).unwrap();
        fs::write(root.join("top.jsonl"), "{}\n").unwrap();
        fs::write(root.join("proj/a.jsonl"), "{}\n").unwrap();
        fs::write(root.join("proj/deeper/b.jsonl"), "{}\n").unwrap();
        let names: Vec<_> = walk_foreign_files("claude", Some(root))
            .into_iter()
            .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.jsonl"]);
    }

    #[test]
    fn tilde_override_expands_to_home() {
        let expanded = expand_tilde("~/cfg");
        if let Some(home) = home_dir() {
            assert_eq!(expanded, home.join("cfg"));
        }
        assert_eq!(expand_tilde("/abs"), PathBuf::from("/abs"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_resolve_inside_the_root_and_escapes_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("proj")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("real.jsonl.data"), "{}\n").unwrap();
        fs::write(outside.join("x.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(root.join("real.jsonl.data"), root.join("proj/link.jsonl"))
            .unwrap();
        std::os::unix::fs::symlink(outside.join("x.jsonl"), root.join("proj/escape.jsonl"))
            .unwrap();
        let found = walk_foreign_files("claude", Some(&root));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].0.ends_with("real.jsonl.data"), "{:?}", found[0].0);
    }

    #[test]
    fn reads_lines_with_invalid_utf8_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("import.jsonl");
        let mut bytes = b"{\"type\":\"user\",\"text\":\"ok\"}\n".to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        bytes.extend_from_slice(b"{\"type\":\"assistant\",\"text\":\"fine\"}\n");
        fs::write(&path, bytes).unwrap();
        let lines = read_json_lines(&path);
        assert_eq!(lines.len(), 2, "{lines:?}");
    }

    #[test]
    fn parses_claude_and_codex_with_merged_turns_and_display_titles() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude.jsonl");
        fs::write(
            &claude,
            concat!(
                r#"{"type":"summary","summary":"A summary"}"#,
                "\n",
                r#"{"type":"user","cwd":"/tmp/ws","sessionId":"claude-1","message":{"role":"user","content":"Hello from Claude"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hi there"},{"type":"tool_use","name":"Read"}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":"<system-reminder>hidden</system-reminder>"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Second reply"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let parsed = parse_claude_session(&claude);
        assert_eq!(parsed.cwd.as_deref(), Some("/tmp/ws"));
        assert_eq!(parsed.session_id.as_deref(), Some("claude-1"));
        assert_eq!(parsed.turns.len(), 2);
        assert_eq!(parsed.turns[0].content, "Hello from Claude");
        assert_eq!(
            parsed.turns[1].content,
            "Hi there\n\n[ran tool: Read]\n\nSecond reply"
        );
        assert_eq!(display_title(&parsed, "claude"), "A summary");

        let codex = dir.path().join("rollout-codex.jsonl");
        fs::write(
            &codex,
            concat!(
                r#"{"type":"session_meta","payload":{"cwd":"/tmp","session_id":"cx-1"}}"#,
                "\n",
                r##"{"type":"response_item","payload":{"type":"message","role":"user","content":"# My request:\n\nDo the thing"}}"##,
                "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":"Starting reply"}}"#,
                "\n",
                r#"{"type":"response_item","payload":{"type":"function_call","name":"shell"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let parsed = parse_codex_session(&codex);
        assert_eq!(parsed.session_id.as_deref(), Some("cx-1"));
        assert_eq!(parsed.turns[0].role, "user");
        assert_eq!(parsed.turns[0].content, "# My request:\n\nDo the thing");
        assert_eq!(
            parsed.turns[1].content,
            "Starting reply\n\n[ran tool: shell]"
        );
        assert_eq!(display_title(&parsed, "codex"), "Do the thing");
    }

    #[test]
    fn browser_pages_handles_and_previews_without_leaking_paths() {
        let dir = tempfile::tempdir().unwrap();
        let claude_root = dir.path().join("claude");
        let project = claude_root.join("proj");
        fs::create_dir_all(&project).unwrap();
        let log = project.join("session.jsonl");
        fs::write(
            &log,
            concat!(
                r#"{"type":"user","cwd":"/tmp","sessionId":"s-1","message":{"role":"user","content":"Question one"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":"Answer one"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let roots = ForeignRoots {
            claude: Some(claude_root.clone()),
            codex: Some(dir.path().join("codex")),
        };
        let page = list_foreign_sessions(Some("claude"), 0, 25, &roots).unwrap();
        let rows = page["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{page}");
        assert_eq!(rows[0]["source"], "claude");
        assert_eq!(rows[0]["title"], "Question one");
        assert_eq!(rows[0]["turn_count"], 2);
        assert_eq!(rows[0]["cwd"], "/tmp");
        let handle = rows[0]["id"].as_str().unwrap().to_owned();
        assert_eq!(handle.len(), 64);
        assert_eq!(page["next_offset"], Value::Null);
        assert_eq!(
            list_foreign_sessions(Some("bogus"), 0, 25, &roots),
            Err(ForeignError::Invalid("Unknown session source".to_owned()))
        );
        assert!(matches!(
            list_foreign_sessions(None, 0, 0, &roots),
            Err(ForeignError::Invalid(_))
        ));
        let profile = dir.path().join("profile");
        let preview = preview_foreign_session(&profile, Some(&handle), &roots).unwrap();
        assert_eq!(preview["total"], 2);
        assert_eq!(preview["already_imported"], Value::Null);
        assert_eq!(preview["truncated"], false);
        let error = preview_foreign_session(&profile, Some("short"), &roots).unwrap_err();
        assert!(matches!(error, ForeignError::Invalid(_)));
    }
    #[test]
    fn normalizes_source_spellings_and_tool_name_fallbacks() {
        assert_eq!(normalize_source(" Claude "), Some("claude"));
        assert_eq!(normalize_source("@Codex"), Some("codex"));
        assert_eq!(normalize_source("@claude-code"), Some("claude"));
        assert_eq!(normalize_source("gemini"), None);
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude.jsonl");
        fs::write(
            &claude,
            concat!(
                r#"{"type":"user","isSidechain":"yes","message":{"role":"user","content":"sidechain should skip"}}"#,
                "\n",
                r#"{"type":"user","isMeta":1,"message":{"role":"user","content":"meta should skip"}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":"question"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"answer"},{"type":"tool_use","name":""}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let parsed = parse_claude_session(&claude);
        assert_eq!(parsed.turns.len(), 2);
        assert_eq!(parsed.turns[0].content, "question");
        assert_eq!(parsed.turns[1].content, "answer\n\n[ran tool: tool]");
        let codex = dir.path().join("rollout-codex.jsonl");
        fs::write(
            &codex,
            r#"{"type":"response_item","payload":{"type":"function_call","name":""}}"#,
        )
        .unwrap();
        let parsed = parse_foreign_session("@CODEX", &codex);
        assert_eq!(parsed.turns.len(), 2);
        assert_eq!(parsed.turns[0].role, "user");
        assert_eq!(parsed.turns[1].content, "[ran tool: tool]");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_does_not_descend_directory_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codex");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("rollout-escape.jsonl"), "{}\n").unwrap();
        fs::write(root.join("real/rollout-ok.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape-dir")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("loop-dir")).unwrap();
        let found = walk_foreign_files("codex", Some(&root));
        let names: Vec<_> = found
            .iter()
            .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["rollout-ok.jsonl"], "{found:?}");
    }

    #[tokio::test]
    async fn browser_import_disambiguates_a_taken_title_with_the_session_id_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let claude_root = dir.path().join("claude");
        let project = claude_root.join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("session.jsonl"),
            concat!(
                r#"{"type":"user","cwd":"/tmp","sessionId":"s-1","message":{"role":"user","content":"Question one"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":"Answer one"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let roots = ForeignRoots {
            claude: Some(claude_root),
            codex: Some(dir.path().join("codex")),
        };
        let page = list_foreign_sessions(Some("claude"), 0, 25, &roots).unwrap();
        let handle = page["sessions"][0]["id"].as_str().unwrap().to_owned();
        let profile = dir.path().join("profile");
        seed_session(
            profile.clone(),
            SeedSession {
                id: SessionId::new_interactive(),
                source: "cli".to_owned(),
                cwd: None,
                title: Some("Question one".to_owned()),
                model: None,
                provider: None,
                parent_session_id: None,
                system_prompt: None,
                messages: vec![Message::User {
                    content: "existing".to_owned(),
                }],
                origin_json: None,
                profile_name: None,
            },
        )
        .await
        .unwrap();
        let imported = import_foreign_browser_session(&profile, Some(&handle), &roots, None)
            .await
            .unwrap();
        let id = imported["session_id"].as_str().unwrap();
        let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
        let title: String = connection
            .query_row(
                "SELECT title FROM session_metadata WHERE session_id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let suffix: String = id
            .chars()
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        assert_eq!(title, format!("Question one ({suffix})"));
    }
}
