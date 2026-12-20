//! Per-session system prompt, assembled once and reused on resume.
//!
//! Upstream persists the assembled prompt in `sessions.system_prompt` and reuses it
//! verbatim on every later turn so the provider's prompt cache keeps matching. It
//! rebuilds only when the stored text is missing or empty, or when its runtime identity
//! (model, provider, working directory) no longer matches. The Rust prompt carries no
//! identity lines, so only the first condition applies here; an imported Python prompt is
//! reused as stored. Request-level system text is never part of the stored prompt.
use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;

use hermes_tools::Tools;

/// Return the session's system prompt: the stored one when present, otherwise assemble
/// it from the persona, memory guidance and memory blocks, persist it, and return it.
/// Rows written before whole prompts were persisted pinned only the memory blocks; those
/// blocks still seed the rebuilt prompt so the session keeps the memory it started with.
pub async fn resolve(
    root: &Path,
    id: &SessionId,
    tools: &mut Tools,
    soul: Option<String>,
) -> Result<Option<String>> {
    // Read before any build, so a request landing mid-build still fires on the next turn.
    let epoch = refresh_epoch(root, id).await?;
    if let Some(stored) = hermes_sqlite::stored_system_prompt(root.to_path_buf(), id.clone())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read stored session system prompt")?
    {
        if epoch > 0 && applied_epoch(root, id).await? < epoch {
            // `hermes sessions refresh-prompts` ran after this prompt was built: rebuild it
            // once from the current sources and stamp the epoch (history is untouched).
            if let Some(fresh) = tools
                .system_prompt(soul)
                .filter(|prompt| !prompt.is_empty())
            {
                stamp(root, id, epoch, Some(fresh.clone())).await?;
                return Ok(Some(fresh));
            }
            stamp(root, id, epoch, None).await?;
        }
        return Ok(Some(stored));
    }
    if let Some(legacy) = hermes_sqlite::legacy_memory_snapshot(root.to_path_buf(), id.clone())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read legacy session memory snapshot")?
    {
        tools.pin_memory_snapshot(legacy);
    }
    let Some(fresh) = tools
        .system_prompt(soul)
        .filter(|prompt| !prompt.is_empty())
    else {
        return Ok(None);
    };
    let pinned = hermes_sqlite::pin_system_prompt(root.to_path_buf(), id.clone(), fresh)
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("persist session system prompt")?;
    if epoch > 0 {
        stamp(root, id, epoch, None).await?;
    }
    Ok(Some(pinned))
}

async fn refresh_epoch(root: &Path, id: &SessionId) -> Result<i64> {
    let (root, id) = (root.to_path_buf(), id.as_str().to_owned());
    tokio::task::spawn_blocking(move || hermes_sqlite::prompt_refresh_epoch(&root, &id))
        .await?
        .map_err(anyhow::Error::from_boxed)
        .context("read the prompt refresh epoch")
}

async fn applied_epoch(root: &Path, id: &SessionId) -> Result<i64> {
    let (root, id) = (root.to_path_buf(), id.as_str().to_owned());
    tokio::task::spawn_blocking(move || hermes_sqlite::applied_prompt_epoch(&root, &id))
        .await?
        .map_err(anyhow::Error::from_boxed)
        .context("read the applied prompt epoch")
}

async fn stamp(root: &Path, id: &SessionId, epoch: i64, prompt: Option<String>) -> Result<()> {
    let (root, id) = (root.to_path_buf(), id.as_str().to_owned());
    tokio::task::spawn_blocking(move || {
        hermes_sqlite::stamp_prompt_epoch(&root, &id, epoch, prompt.as_deref())
    })
    .await?
    .map_err(anyhow::Error::from_boxed)
    .context("record the prompt refresh epoch")
}
