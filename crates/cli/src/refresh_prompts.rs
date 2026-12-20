//! `hermes sessions refresh-prompts` — ask continuing sessions to rebuild their stored system prompt.
//!
//! Ports `hermes_cli/sessions_cmd.py::_cmd_refresh_prompts`: records a refresh epoch in the
//! profile's store (profile-wide, or for one session resolved through its compression tip).
//! Sessions adopt it on their next turn in `hermes_gateway::session_prompt::resolve*`.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;
use hermes_sqlite::SessionTargetLookup;

pub async fn run(root: &Path, session: Option<String>, json: bool) -> Result<bool> {
    let root = root.to_path_buf();
    let (session_id, count) = match session {
        Some(target) => {
            let lookup_root = root.clone();
            let lookup_target = target.clone();
            let resolved = tokio::task::spawn_blocking(move || {
                hermes_sqlite::lookup_session_target(&lookup_root, &lookup_target)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("resolve session")?;
            let resolved = match resolved {
                SessionTargetLookup::Resolved(id) => id,
                SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                    println!("No session matches '{target}'.");
                    return Ok(false);
                }
            };
            // A compressed conversation continues on its tip; a request keyed on the ended
            // root never fires.
            let tip_root = root.clone();
            let tip = tokio::task::spawn_blocking(move || {
                hermes_sqlite::compression_tip(&tip_root, &resolved)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("resolve the compression tip")?;
            let id: SessionId = tip.parse().context("parse session id")?;
            let count = u64::from(
                hermes_sqlite::stored_system_prompt(root.clone(), id.clone())
                    .await
                    .map_err(anyhow::Error::from_boxed)
                    .context("read stored system prompt")?
                    .is_some(),
            );
            (Some(id), count)
        }
        None => {
            let count_root = root.clone();
            let count = tokio::task::spawn_blocking(move || {
                hermes_sqlite::count_sessions_with_stored_prompt(&count_root)
            })
            .await?
            .map_err(anyhow::Error::from_boxed)
            .context("count stored system prompts")?;
            (None, count)
        }
    };

    let session_text = session_id.as_ref().map(|id| id.as_str().to_owned());
    let request_root = root.clone();
    let request_target = session_text.clone();
    let epoch = tokio::task::spawn_blocking(move || {
        hermes_sqlite::request_prompt_refresh(&request_root, request_target.as_deref())
    })
    .await?
    .map_err(anyhow::Error::from_boxed)
    .context("record the refresh request")?;

    if json {
        // Python's json.dumps spacing, as upstream prints it.
        println!(
            "{{\"epoch\": {epoch}, \"session_id\": {}, \"sessions\": {count}}}",
            serde_json::to_string(&session_text)?
        );
    } else {
        let scope = session_text
            .as_deref()
            .unwrap_or("every session in this profile");
        println!(
            "Requested a system prompt refresh for {scope} ({count} session(s) with a stored prompt)."
        );
        println!(
            "Each rebuilds its prompt from the current SOUL.md, skills and context files on its next turn (one prompt-cache miss per session); conversation history is kept."
        );
    }
    Ok(true)
}
