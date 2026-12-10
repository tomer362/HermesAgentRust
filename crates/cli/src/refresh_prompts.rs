//! `hermes sessions refresh-prompts` — ask continuing sessions to rebuild their stored system prompt.
//!
//! Ports the local slice of upstream `hermes_cli/sessions_cmd.py::_cmd_refresh_prompts`: clear
//! the stored prompt for one session or every session so the next turn rebuilds it from the
//! current SOUL.md, skills and context files. The upstream epoch survives restarts and is
//! consumed per turn; the port clears immediately.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;
use hermes_sqlite::SessionTargetLookup;

pub async fn run(root: &Path, session: Option<String>, json: bool) -> Result<bool> {
    let (session_id, count) = match session {
        Some(target) => {
            let resolved = hermes_sqlite::lookup_session_target(root, &target)
                .map_err(anyhow::Error::from_boxed)
                .context("resolve session")?;
            let resolved = match resolved {
                SessionTargetLookup::Resolved(id) => id,
                SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                    println!("No session matches '{target}'.");
                    return Ok(false);
                }
            };
            let id: SessionId = resolved.parse().context("parse session id")?;
            let count = hermes_sqlite::stored_system_prompt(root.to_path_buf(), id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read stored system prompt")?
                .is_some() as u64;
            (Some(id), count)
        }
        None => {
            let prompts = hermes_sqlite::stored_prompts(root)
                .map_err(anyhow::Error::from_boxed)
                .context("scan stored system prompts")?;
            (None, prompts.len() as u64)
        }
    };

    let session_text = session_id.as_ref().map(SessionId::as_str);
    hermes_sqlite::clear_stored_prompts(root, session_text)
        .map_err(anyhow::Error::from_boxed)
        .context("clear stored system prompts")?;
    let epoch = chrono::Utc::now().timestamp();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "epoch": epoch,
                "session_id": session_text,
                "sessions": count,
            }))?
        );
    } else {
        let scope = session_text.map_or("every session in this profile", |id| id);
        println!(
            "Requested a system prompt refresh for {scope} ({count} session(s) with a stored prompt)."
        );
        println!(
            "Each rebuilds its prompt from the current SOUL.md, skills and context files on its next turn (one prompt-cache miss per session); conversation history is kept."
        );
    }
    Ok(true)
}
