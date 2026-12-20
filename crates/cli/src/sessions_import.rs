//! `hermes sessions import` — pull a Claude Code or Codex CLI conversation into the session store.
//!
//! Ports upstream `hermes_cli/foreign_sessions.py`: discover JSONL logs under each tool's store
//! (honoring `CLAUDE_CONFIG_DIR`/`CODEX_HOME`), parse user/assistant turns, merge consecutive
//! same-role turns into a strictly alternating history, and import one as an ordinary `cli`
//! session. Foreign files are read only. The gateway-mediated import path is not used here: the
//! CLI owns the profile's store directly.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use regex::Regex;
use serde_json::Value;

const TITLE_MAX: usize = 60;
const PICK_LIMIT: usize = 25;

/// A discoverable session in another tool's on-disk store.
#[derive(Clone, Debug)]
struct ForeignSession {
    source: String,
    path: PathBuf,
    mtime: SystemTime,
    cwd: Option<String>,
    title_guess: Option<String>,
    turn_count: usize,
}

impl ForeignSession {
    fn label(&self) -> String {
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
            truncate_chars(title, TITLE_MAX)
        )
    }
}

fn source_label(source: &str) -> &'static str {
    match source {
        "claude" => "Claude Code",
        "codex" => "Codex CLI",
        _ => "Foreign session",
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max.saturating_sub(1)).collect::<String>();
    truncated.push('\u{2026}');
    truncated
}

/// User-message texts that are injected context wrappers, not typed input.
fn wrapper_tags() -> &'static Regex {
    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    WRAPPER.get_or_init(|| {
        Regex::new(
            r"(?i)^<(?:user_instructions|environment_context|recommended_plugins|skills_instructions|permissions[_-]instructions|turn_context|command-name|command-message|local-command-stdout|system-reminder)\b",
        )
        .expect("wrapper tag pattern is valid")
    })
}

/// Parsed JSON objects, silently skipping unparseable lines (and a UTF-8 BOM on the first line).
fn read_json_lines(path: &Path) -> Vec<Value> {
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
                map.get("name").and_then(Value::as_str).unwrap_or("tool")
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
fn merge_turns(raw: Vec<(&'static str, String)>) -> Vec<Message> {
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
        .map(|(role, content)| match role {
            "user" => Message::User { content },
            _ => Message::Assistant {
                content,
                reasoning: Vec::new(),
            },
        })
        .collect()
}

/// First user line, used for the imported title.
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

struct Parsed {
    raw_turns: Vec<(&'static str, String)>,
    cwd: Option<String>,
    title_guess: Option<String>,
}

fn parse_claude_session(path: &Path) -> Parsed {
    let mut raw_turns = Vec::new();
    let mut cwd = None;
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
                if !object
                    .get("isSidechain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && !object
                        .get("isMeta")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
            {
                if cwd.is_none() {
                    cwd = object.get("cwd").and_then(Value::as_str).map(str::to_owned);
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
    let title_guess = summary
        .clone()
        .or_else(|| first_user_line(&raw_turns).map(|line| truncate_chars(&line, TITLE_MAX * 2)));
    Parsed {
        raw_turns,
        cwd,
        title_guess,
    }
}

fn parse_codex_session(path: &Path) -> Parsed {
    let mut raw_turns = Vec::new();
    let mut cwd = None;
    for object in read_json_lines(path) {
        let Some(payload) = object.get("payload").filter(|value| value.is_object()) else {
            continue;
        };
        match object.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(value) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(value.to_owned());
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
                        .or_else(|| payload.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    raw_turns.push(("assistant", format!("[ran tool: {name}]")));
                }
                _ => {}
            },
            _ => {}
        }
    }
    let title_guess = first_user_line(&raw_turns).map(|line| truncate_chars(&line, TITLE_MAX * 2));
    Parsed {
        raw_turns,
        cwd,
        title_guess,
    }
}

fn parser(source: &str) -> fn(&Path) -> Parsed {
    match source {
        "codex" => parse_codex_session,
        _ => parse_claude_session,
    }
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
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
    let (parts, env_var, env_subdir) = match source {
        "claude" => ((".claude", "projects"), "CLAUDE_CONFIG_DIR", "projects"),
        "codex" => ((".codex", "sessions"), "CODEX_HOME", "sessions"),
        _ => return None,
    };
    if let Some(override_dir) = env::var(env_var)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Some(expand_tilde(&override_dir).join(env_subdir));
    }
    home_dir().map(|home| home.join(parts.0).join(parts.1))
}

/// Candidate paths: claude `*/*.jsonl` (one directory level, top-level files skipped), codex
/// `rollout-*.jsonl` anywhere below the root.
fn collect_files(dir: &Path, source: &str, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if source == "codex" || depth == 0 {
                collect_files(&path, source, depth + 1, out);
            }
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

/// Regular log files of `source` under `root` (default: the env-aware store), newest first.
/// Symlinks are followed, but only files that resolve inside the canonical root are kept, and the
/// resolved paths are returned (upstream `_walk`).
fn walk(source: &str, root: Option<&Path>) -> Vec<(PathBuf, SystemTime)> {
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
    found.sort_by_key(|item| std::cmp::Reverse(item.1));
    found
}

fn list_sessions(source: &str, root: Option<&Path>) -> Vec<ForeignSession> {
    let parse = parser(source);
    let mut sessions = Vec::new();
    for (path, mtime) in walk(source, root) {
        let parsed = parse(&path);
        if parsed.raw_turns.is_empty() {
            continue;
        }
        sessions.push(ForeignSession {
            source: source.to_owned(),
            path,
            mtime,
            cwd: parsed.cwd,
            title_guess: parsed.title_guess,
            turn_count: parsed.raw_turns.len(),
        });
    }
    sessions
}

/// List foreign sessions across both sources, newest first.
fn gather(source: Option<&str>) -> Vec<ForeignSession> {
    let mut sessions = Vec::new();
    for name in ["claude", "codex"] {
        if source.is_none_or(|wanted| wanted == name) {
            sessions.extend(list_sessions(name, None));
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.mtime));
    sessions.truncate(PICK_LIMIT);
    sessions
}

fn format_mtime(mtime: SystemTime) -> String {
    let datetime: chrono::DateTime<chrono::Local> = mtime.into();
    datetime.format("%Y-%m-%d %H:%M").to_string()
}

/// Interactive numbered picker; `None` when nothing was chosen.
fn pick(source: Option<&str>) -> Option<ForeignSession> {
    let sessions = gather(source);
    if sessions.is_empty() {
        let where_ = match source {
            Some(name) => source_label(name),
            None => "Claude Code or Codex CLI",
        };
        println!("No {where_} sessions found on this machine.");
        return None;
    }
    println!("Foreign sessions (newest first):");
    for (index, session) in sessions.iter().enumerate() {
        let workspace = session.cwd.as_deref().map_or(String::new(), |cwd| {
            let base = cwd
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(cwd);
            format!("  ({base})")
        });
        println!(
            "  {:>2}. {}  {}{}  [{} turns]",
            index + 1,
            format_mtime(session.mtime),
            session.label(),
            workspace,
            session.turn_count
        );
    }
    if !io::stdin().is_terminal() {
        println!(
            "Non-interactive terminal \u{2014} pass the file path directly:\n  hermes sessions import --from claude|codex <path>"
        );
        return None;
    }
    print!(
        "Import which session? [1-{}, empty to cancel] ",
        sessions.len()
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return None;
    }
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(index) = trimmed.parse::<usize>() else {
        println!("Not a number: {trimmed}");
        return None;
    };
    if index == 0 || index > sessions.len() {
        println!("Out of range: {index}");
        return None;
    }
    sessions.get(index - 1).cloned()
}

fn infer_source(path: &str) -> Option<&'static str> {
    let mut source = None;
    if path.contains("/.claude/") || (path.ends_with(".jsonl") && path.contains("claude")) {
        source = Some("claude");
    }
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if path.contains("/.codex/") || name.starts_with("rollout-") {
        source = Some("codex");
    }
    source
}

/// Import one foreign session into the profile's store; returns the new session id.
pub async fn run(
    root: &Path,
    from: Option<String>,
    path: Option<String>,
) -> Result<Option<SessionId>> {
    let source = from.as_deref().unwrap_or_default();
    if !source.is_empty() && source != "claude" && source != "codex" {
        bail!("unknown foreign session source: {source}");
    }

    let (source, chosen_path) = if let Some(path) = path {
        if !Path::new(&path).exists() {
            println!("Error: file not found: {path}");
            return Ok(None);
        }
        let source = if source.is_empty() {
            match infer_source(&path) {
                Some(source) => source.to_owned(),
                None => {
                    println!("Cannot infer source from path; pass --from claude|codex.");
                    return Ok(None);
                }
            }
        } else {
            source.to_owned()
        };
        (source, PathBuf::from(path))
    } else {
        let Some(picked) = pick(if source.is_empty() {
            None
        } else {
            Some(source)
        }) else {
            return Ok(None);
        };
        (picked.source, picked.path)
    };

    let parsed = parser(&source)(&chosen_path);
    if parsed.raw_turns.is_empty() {
        println!(
            "Error: No user/assistant conversation turns found in {}",
            chosen_path.display()
        );
        return Ok(None);
    }
    let title_line = first_user_line(&parsed.raw_turns).unwrap_or_else(|| {
        chosen_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("imported session")
            .to_owned()
    });
    let title = format!(
        "Imported from {}: {}",
        source_label(&source),
        truncate_chars(&title_line, TITLE_MAX)
    );

    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.to_path_buf(), id.clone(), false)
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("open imported session")?;
    session
        .append(&merge_turns(parsed.raw_turns))
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("write imported messages")?;
    let cwd = parsed.cwd.filter(|cwd| Path::new(cwd).is_dir());
    hermes_sqlite::set_session_identity(root.to_path_buf(), id.clone(), "cli", cwd.as_deref())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("record imported provenance")?;
    let _ = session.set_title(title).await;

    println!(
        "\u{2713} Imported {} session as {}",
        source_label(&source),
        id.as_str()
    );
    println!("  Continue it with:  hermes --resume {}", id.as_str());
    Ok(Some(id))
}

#[cfg(test)]
mod utf8_tests {
    use super::*;

    #[test]
    fn reads_lines_with_invalid_utf8_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("import.jsonl");
        let mut bytes = b"{\"type\":\"user\",\"text\":\"ok\"}\n".to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        bytes.extend_from_slice(b"{\"type\":\"assistant\",\"text\":\"fine\"}\n");
        std::fs::write(&path, bytes).unwrap();
        let lines = read_json_lines(&path);
        assert_eq!(lines.len(), 2, "{lines:?}");
    }
}

#[cfg(test)]
mod walk_tests {
    use super::*;

    #[test]
    fn claude_matches_one_directory_level_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("proj/deeper")).unwrap();
        fs::write(root.join("top.jsonl"), "{}\n").unwrap();
        fs::write(root.join("proj/a.jsonl"), "{}\n").unwrap();
        fs::write(root.join("proj/deeper/b.jsonl"), "{}\n").unwrap();
        let names: Vec<_> = walk("claude", Some(root))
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
        let found = walk("claude", Some(&root));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].0.ends_with("real.jsonl.data"), "{:?}", found[0].0);
    }
}
