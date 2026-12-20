//! `hermes sessions retitle-skills` — repair titles auto-generated from a `/skill` body.
//!
//! Ports the local slice of upstream `hermes_cli/sessions_cmd.py::_cmd_retitle_skills`: scan
//! sessions whose user message carries a skill scaffold, recover what the user typed, derive a
//! title from it and optionally write it back. Upstream's auxiliary-model title generator is not
//! ported; the deterministic first-line title is the port's fallback.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;
use hermes_sqlite::SqliteSession;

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

/// Drop leading slash-command tokens and collapse the first typed line into a title.
fn derive_title(typed: &str) -> String {
    let mut rest = typed.trim();
    while rest.starts_with('/') {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        rest = rest[end..].trim_start();
    }
    let line = rest
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&line, TITLE_MAX)
}

/// A session whose first active user message is a `/skill` scaffold, with the stored title.
struct ScaffoldedSession {
    session_id: String,
    title: Option<String>,
    content: String,
}

/// Up to `limit` sessions whose first non-rewound user row carries a skill scaffold, newest
/// first (upstream `list_skill_scaffolded_sessions`). Read-only: nothing is created or locked.
fn skill_scaffolded_sessions(root: &Path, limit: u32) -> Result<Vec<ScaffoldedSession>> {
    use rusqlite::{Connection, OpenFlags};
    let Ok(root) = root.canonicalize() else {
        return Ok(Vec::new());
    };
    let db_path = root.join("sessions.sqlite3");
    match std::fs::symlink_metadata(&db_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => anyhow::bail!("profile session database must be a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let connection = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    let has_table = |name: &str| -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )
    };
    if !has_table("messages")? || !has_table("session_metadata")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT sm.session_id, sm.title, m.payload FROM messages m \
         JOIN session_metadata sm ON sm.session_id = m.session_id \
         WHERE json_valid(m.payload) AND json_extract(m.payload, '$.role') = 'user' \
           AND (m.active IS NULL OR m.active != 0) \
           AND m.sequence = (SELECT MIN(sequence) FROM messages first \
                             WHERE first.session_id = m.session_id \
                               AND json_valid(first.payload) \
                               AND json_extract(first.payload, '$.role') = 'user' \
                               AND (first.active IS NULL OR first.active != 0)) \
         ORDER BY COALESCE(sm.ended_at, sm.started_at, 0) DESC, m.sequence",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut seen = std::collections::HashSet::new();
    let mut sessions = Vec::new();
    for row in rows {
        let (session_id, title, payload) = row?;
        if seen.contains(&session_id) || sessions.len() >= limit.max(1) as usize {
            continue;
        }
        let Ok(serde_json::Value::Object(payload)) =
            serde_json::from_str::<serde_json::Value>(&payload)
        else {
            continue;
        };
        let Some(content) = payload.get("content").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if hermes_runtime::compaction::typed_user_text(content) == content {
            continue;
        }
        seen.insert(session_id.clone());
        sessions.push(ScaffoldedSession {
            session_id,
            title,
            content: content.to_owned(),
        });
    }
    Ok(sessions)
}

pub async fn run(root: &Path, apply: bool, limit: u32) -> Result<bool> {
    let candidates =
        skill_scaffolded_sessions(root, limit).context("scan skill-scaffolded sessions")?;
    if candidates.is_empty() {
        println!("No sessions were titled from a /skill invocation.");
        return Ok(true);
    }
    let mode = if apply {
        ""
    } else {
        " (dry run \u{2014} pass --apply to write)"
    };
    println!(
        "{} session(s) opened with a /skill{mode}:",
        candidates.len()
    );
    let mut changed = 0;
    for candidate in candidates {
        let typed = hermes_runtime::compaction::typed_user_text(&candidate.content);
        let title = derive_title(&typed);
        if title.is_empty() || !title.chars().next().is_some_and(char::is_alphanumeric) {
            println!(
                "  {}\n    kept {:?} \u{2014} got {title:?}",
                candidate.session_id,
                candidate.title.as_deref().unwrap_or("")
            );
            continue;
        }
        if candidate.title.as_deref() == Some(title.as_str()) {
            continue;
        }
        println!(
            "  {}\n    {:?}\n    \u{2192} {title:?}",
            candidate.session_id,
            candidate.title.as_deref().unwrap_or("")
        );
        changed += 1;
        if !apply {
            continue;
        }
        let id: SessionId = candidate.session_id.parse().context("parse session id")?;
        let session = SqliteSession::open(root.to_path_buf(), id.clone(), true)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("open session")?;
        let mut deduped = title.clone();
        let mut stored = false;
        for generation in 0..10 {
            let candidate_title = if generation == 0 {
                title.clone()
            } else {
                format!("{title} #{}", generation + 1)
            };
            match session.set_title(candidate_title.clone()).await {
                Ok(None) => {
                    deduped = candidate_title;
                    stored = true;
                    break;
                }
                Ok(Some(_)) => continue,
                Err(error) => {
                    println!("    skipped: {error}");
                    break;
                }
            }
        }
        if !stored {
            println!("    skipped: title is already taken");
            changed -= 1;
        } else if deduped != title {
            println!("    (renamed to {deduped:?} \u{2014} title was taken)");
        }
    }
    if changed == 0 {
        println!("  every title already reflects the user's request.");
    } else if apply {
        println!("\u{2713} Re-titled {changed} session(s).");
    }
    Ok(true)
}
