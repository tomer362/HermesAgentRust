//! `hermes sessions import` — pull a Claude Code or Codex CLI conversation into the session store.
//!
//! Ports upstream `hermes_cli/foreign_sessions.py`: discovery, parsing and turn normalization live
//! in `hermes_sqlite::foreign_sessions` so the CLI and RPC `session.foreign.*` browser share one
//! implementation. Foreign files are read only. The CLI owns the profile's store directly.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use hermes_sqlite::foreign_sessions::{
    ForeignRoots, ForeignSession, ForeignTurn, gather_foreign_sessions, normalize_source,
    parse_foreign_session, source_label,
};

const PICK_LIMIT: usize = 25;
const TITLE_MAX: usize = 60;

fn truncate_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max.saturating_sub(1)).collect::<String>();
    truncated.push('\u{2026}');
    truncated
}

fn first_user_line(turns: &[ForeignTurn]) -> Option<String> {
    turns
        .iter()
        .find(|turn| turn.role == "user" && !turn.content.trim().is_empty())
        .map(|turn| {
            turn.content
                .trim()
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
}

fn format_mtime(mtime: f64) -> String {
    let system = if mtime > 0.0 {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(mtime)
    } else {
        SystemTime::UNIX_EPOCH
    };
    let datetime: chrono::DateTime<chrono::Local> = system.into();
    datetime.format("%Y-%m-%d %H:%M").to_string()
}

fn session_label(session: &ForeignSession) -> String {
    let title = session
        .title_guess
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            session
                .path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
        });
    format!(
        "[{}] {}",
        source_label(&session.source),
        truncate_chars(title, TITLE_MAX)
    )
}

/// Interactive numbered picker; `None` when nothing was chosen.
fn pick(source: Option<&str>) -> Option<ForeignSession> {
    let sessions = gather_foreign_sessions(source, &ForeignRoots::from_env(), PICK_LIMIT);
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
            session_label(session),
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
    // Fold Windows separators so the same path shapes infer on every platform (a codex match
    // wins over a claude match, matching upstream).
    let normalized = path.replace('\\', "/");
    let mut source = None;
    if normalized.contains("/.claude/")
        || (normalized.ends_with(".jsonl") && normalized.contains("claude"))
    {
        source = Some("claude");
    }
    let name = Path::new(&normalized)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if normalized.contains("/.codex/") || name.starts_with("rollout-") {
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
    let raw_source = from.as_deref().unwrap_or_default().trim();
    let source = if raw_source.is_empty() {
        None
    } else {
        Some(
            normalize_source(raw_source)
                .ok_or_else(|| anyhow::anyhow!("Unknown foreign session source: {raw_source}"))?,
        )
    };

    let (source, chosen_path) = if let Some(path) = path {
        if !Path::new(&path).is_file() {
            println!("Error: file not found: {path}");
            return Ok(None);
        }
        let source = match source {
            Some(source) => source.to_owned(),
            None => match infer_source(&path) {
                Some(source) => source.to_owned(),
                None => {
                    println!("Cannot infer source from path; pass --from claude|codex.");
                    return Ok(None);
                }
            },
        };
        (source, PathBuf::from(path))
    } else {
        let Some(picked) = pick(source) else {
            return Ok(None);
        };
        (picked.source, picked.path)
    };

    let parsed = parse_foreign_session(&source, &chosen_path);
    if parsed.turns.is_empty() {
        println!(
            "Error: No user/assistant conversation turns found in {}",
            chosen_path.display()
        );
        return Ok(None);
    }
    let title_line = first_user_line(&parsed.turns).unwrap_or_else(|| {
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
    let messages: Vec<Message> = parsed.turns.iter().map(ForeignTurn::to_message).collect();

    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.to_path_buf(), id.clone(), false)
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("open imported session")?;
    session
        .append(&messages)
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
mod tests {
    use super::infer_source;

    #[test]
    fn infers_sources_across_path_separators_and_prefers_codex() {
        assert_eq!(
            infer_source("/tmp/.claude/projects/p/log.jsonl"),
            Some("claude")
        );
        assert_eq!(
            infer_source(r"C:\Users\me\.claude\projects\p\log.jsonl"),
            Some("claude")
        );
        assert_eq!(
            infer_source(r"C:\Users\me\.codex\sessions\rollout-x.jsonl"),
            Some("codex")
        );
        assert_eq!(
            infer_source("/tmp/.claude/claude-and-rollout-x.jsonl"),
            Some("codex")
        );
        assert_eq!(infer_source("/tmp/random.jsonl"), None);
    }
}
