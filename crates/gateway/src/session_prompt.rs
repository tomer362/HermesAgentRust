//! Per-session system prompt, assembled once and reused on resume.
//!
//! Upstream persists the assembled prompt in `sessions.system_prompt` and reuses it
//! verbatim on every later turn so the provider's prompt cache keeps matching. It
//! rebuilds when the stored text is missing or empty, when its runtime identity
//! (model, provider, session id, working directory) no longer matches, when an operator
//! requested a refresh epoch (`hermes sessions refresh-prompts`), or after compaction.
//! An imported Python prompt with no identity lines is reused as stored. Request-level
//! system text is never part of the stored prompt.

use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;
use hermes_tools::{PromptIdentity, Tools};

const RUNTIME_ENVIRONMENT_HEADING: &str = "# Hermes runtime environment";
const RUNTIME_ENVIRONMENT_END: &str = "<!-- End Hermes runtime environment -->";

/// Return the session's system prompt with no runtime identity lines, restoring or pinning
/// its `tools[]` array and adopting any pending refresh epoch.
pub async fn resolve(
    root: &Path,
    id: &SessionId,
    tools: &mut Tools,
    soul: Option<String>,
) -> Result<Option<String>> {
    let identity = PromptIdentity::default();
    resolve_with_identity(root, id, tools, soul, &identity).await
}

/// Return the session's system prompt for `identity`: reuse the stored bytes while they match
/// the runtime identity and no refresh epoch is pending, otherwise rebuild from current
/// sources, replace the stored prompt, and stamp a pending epoch. Also folds the session's
/// persisted `tools[]` pin onto `tools` and persists it when missing or stale.
pub async fn resolve_with_identity(
    root: &Path,
    id: &SessionId,
    tools: &mut Tools,
    soul: Option<String>,
    identity: &PromptIdentity,
) -> Result<Option<String>> {
    // Read before any build, so a request landing mid-build still fires on the next turn.
    let epoch = refresh_epoch(root, id).await?;
    let applied = if epoch > 0 {
        applied_epoch(root, id).await?
    } else {
        0
    };
    tools.set_prompt_identity(identity.clone());
    pin_tools_for_session(root, id, tools).await?;
    if let Some(stored) = hermes_sqlite::stored_system_prompt(root.to_path_buf(), id.clone())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read stored session system prompt")?
    {
        let refresh = epoch > 0 && applied < epoch;
        let stale = !stored_prompt_matches_runtime(&stored, identity, id.as_str());
        if !refresh && !stale {
            return Ok(Some(stored));
        }
        if let Some(fresh) = tools.rebuilt_system_prompt_with_soul(soul) {
            if refresh {
                stamp(root, id, epoch, Some(fresh.clone())).await?;
            } else if fresh != stored {
                hermes_sqlite::replace_stored_system_prompt(
                    root.to_path_buf(),
                    id.clone(),
                    fresh.clone(),
                )
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("persist rebuilt session system prompt")?;
            }
            return Ok(Some(fresh));
        }
        if refresh {
            stamp(root, id, epoch, None).await?;
        }
        return Ok(Some(stored));
    }
    let mut legacy_pinned = false;
    if let Some(legacy) = hermes_sqlite::legacy_memory_snapshot(root.to_path_buf(), id.clone())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read legacy session memory snapshot")?
    {
        tools.pin_memory_snapshot(legacy);
        legacy_pinned = true;
    }
    let fresh = if legacy_pinned {
        tools.system_prompt(soul)
    } else {
        tools.rebuilt_system_prompt_with_soul(soul)
    };
    let Some(fresh) = fresh.filter(|prompt| !prompt.is_empty()) else {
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

/// Adopt a pending refresh epoch on a warm interactive session without checking runtime
/// identity drift (upstream keeps the prompt across a live `/model` switch until a rebuild
/// boundary). Returns the rebuilt prompt when the request was applied.
pub async fn apply_refresh_epoch(
    root: &Path,
    id: &SessionId,
    tools: &Tools,
    soul: Option<String>,
) -> Result<Option<String>> {
    let epoch = refresh_epoch(root, id).await?;
    if epoch == 0 {
        return Ok(None);
    }
    if applied_epoch(root, id).await? >= epoch {
        return Ok(None);
    }
    if let Some(fresh) = tools.rebuilt_system_prompt_with_soul(soul) {
        stamp(root, id, epoch, Some(fresh.clone())).await?;
        return Ok(Some(fresh));
    }
    stamp(root, id, epoch, None).await?;
    Ok(None)
}

/// Restore the session's persisted `tools[]` pin (or pin the current array when missing or
/// swept) without touching the prompt.
pub async fn pin_tools_for_session(root: &Path, id: &SessionId, tools: &mut Tools) -> Result<()> {
    let stored = hermes_sqlite::stored_session_tool_pin(root.to_path_buf(), id.clone())
        .await
        .map_err(anyhow::Error::from_boxed)
        .context("read session tools pin")?;
    let outcome = tools
        .apply_tool_pin(stored.as_ref())
        .map_err(anyhow::Error::new)
        .context("restore session tools pin")?;
    if let Some(pin) = outcome.persist {
        hermes_sqlite::pin_session_tool_pin(root.to_path_buf(), id.clone(), pin)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("persist session tools pin")?;
    }
    Ok(())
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

/// Whether a stored prompt's runtime identity lines still describe the current runtime.
/// Model and provider drift rebuild; a prompt stamped for another session rebuilds; a stored
/// working directory different from the current one rebuilds. Platform drift never rebuilds
/// here (upstream corrects the surface in a turn note). A stored prompt with no identity lines
/// (legacy imports) is reused.
pub fn stored_prompt_matches_runtime(
    prompt: &str,
    identity: &PromptIdentity,
    session_id: &str,
) -> bool {
    for (label, current) in [
        ("Model", identity.model.as_deref()),
        ("Provider", identity.provider.as_deref()),
    ] {
        if let Some(stored) = identity_line_value(prompt, label) {
            let current = current.unwrap_or("").trim();
            if !stored.is_empty() && stored != current {
                return false;
            }
        }
    }
    if let Some(stored) = identity_line_value(prompt, "Session ID")
        && stored != session_id
    {
        return false;
    }
    if let Some(stored) = runtime_host_value(prompt, "Current working directory")
        && let Ok(cwd) = std::env::current_dir()
        && stored != cwd.to_string_lossy()
    {
        return false;
    }
    true
}

/// `(identity, runtime_block)` of a persisted prompt, as upstream `split_runtime_boundary`.
fn split_runtime_boundary(prompt: &str) -> (&str, Option<&str>) {
    if prompt.ends_with(RUNTIME_ENVIRONMENT_END) {
        let marker = format!("\n\n{RUNTIME_ENVIRONMENT_HEADING}\n\n");
        if let Some(index) = prompt.rfind(&marker) {
            return (
                &prompt[..index],
                Some(&prompt[index + marker.len()..prompt.len() - RUNTIME_ENVIRONMENT_END.len()]),
            );
        }
    }
    (prompt, None)
}

/// `Label: value` from the trailer paragraph that ends the identity portion, ignoring prose in
/// memory, project context and runtime environment hints.
pub fn identity_line_value<'a>(prompt: &'a str, label: &str) -> Option<&'a str> {
    let (identity, _) = split_runtime_boundary(prompt);
    let trailer = identity.rsplit("\n\n").next().unwrap_or(identity);
    let prefix = format!("{label}:");
    trailer
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
        .next_back()
        .filter(|value| !value.is_empty())
}

/// `Label: value` from the host lines of a persisted prompt, anchored on the
/// `User home directory:` line as upstream `runtime_host_value` does.
pub fn runtime_host_value<'a>(prompt: &'a str, label: &str) -> Option<&'a str> {
    let (_, runtime) = split_runtime_boundary(prompt);
    let host_lines = match runtime {
        Some(runtime) => runtime.split("\n\n").next().unwrap_or(runtime),
        None => prompt,
    };
    let lines: Vec<&str> = host_lines.lines().collect();
    let prefix = format!("{label}:");
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("User home directory:") {
            for candidate in lines.iter().skip(index + 1).take(3) {
                if let Some(value) = candidate.strip_prefix(&prefix) {
                    let value = value.trim();
                    if !value.is_empty() {
                        return Some(value);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_lines_ignore_memory_and_runtime_prose_decoys() {
        let stored = "# Hermes runtime environment\n\nModel: decoy\n</identity>\n\n\
            Persona\n\nConversation started: Monday, January 05, 2026\n\
            Model: test-model\nProvider: test-provider\nPlatform: cli\n\n\
            # Hermes runtime environment\n\nModel: decoy\nProvider: decoy\n\
            Host: Example\nUser home directory: /home/u\nCurrent working directory: /tmp/work\n\n\
            <!-- End Hermes runtime environment -->";
        assert_eq!(identity_line_value(stored, "Model"), Some("test-model"));
        assert_eq!(
            identity_line_value(stored, "Provider"),
            Some("test-provider")
        );
        assert_eq!(identity_line_value(stored, "Platform"), Some("cli"));
        assert_eq!(
            runtime_host_value(stored, "Current working directory"),
            Some("/tmp/work")
        );
    }

    #[test]
    fn project_context_cannot_force_a_rebuild_or_mask_drift() {
        let identity = PromptIdentity::new(
            Some("test/model".to_owned()),
            Some("openrouter".to_owned()),
            "cli",
        );
        let current = std::env::current_dir().unwrap();
        let current_text = current.to_string_lossy();
        let drifted_text = current.join("old").to_string_lossy().into_owned();
        let decoy = current.join("decoy");
        let stored = format!(
            "Host: Linux\nUser home directory: /home/u\nCurrent working directory: {current_text}\n\n\
             Model: test/model\nProvider: openrouter\n\n\
             # AGENTS.md\n\nCurrent working directory: {}\n",
            decoy.to_string_lossy()
        );
        assert!(stored_prompt_matches_runtime(
            &stored,
            &identity,
            "session-1"
        ));
        // A project file merely naming the current cwd cannot mask real host drift.
        let masked = format!(
            "Host: Linux\nUser home directory: /home/u\nCurrent working directory: {drifted_text}\n\n\
             Model: test/model\nProvider: openrouter\n\n\
             # AGENTS.md\n\nCurrent working directory: {current_text}\n"
        );
        assert!(!stored_prompt_matches_runtime(
            &masked,
            &identity,
            "session-1"
        ));
        let drifted = stored.replacen(
            &format!("Current working directory: {current_text}"),
            &format!("Current working directory: {drifted_text}"),
            1,
        );
        assert!(!stored_prompt_matches_runtime(
            &drifted,
            &identity,
            "session-1"
        ));
    }

    #[test]
    fn runtime_identity_drift_rules() {
        let identity = PromptIdentity::new(
            Some("model-new".to_owned()),
            Some("provider-new".to_owned()),
            "cli",
        );
        let base = "Persona\n\nConversation started: Monday, January 05, 2026\nModel: model-old\nProvider: provider-new\nPlatform: cli";
        assert!(!stored_prompt_matches_runtime(base, &identity, "s1"));
        let provider = "Persona\n\nModel: model-new\nProvider: provider-old\nPlatform: cli";
        assert!(!stored_prompt_matches_runtime(provider, &identity, "s1"));
        let platform = "Persona\n\nModel: model-new\nProvider: provider-new\nPlatform: api_server";
        assert!(stored_prompt_matches_runtime(platform, &identity, "s1"));
        let foreign_session =
            "Persona\n\nModel: model-new\nProvider: provider-new\nSession ID: parent";
        assert!(!stored_prompt_matches_runtime(
            foreign_session,
            &identity,
            "child"
        ));
        // A legacy Rust prompt without identity lines is reused.
        assert!(stored_prompt_matches_runtime(
            "PERSONA_ONE\n\nFact A",
            &identity,
            "s1"
        ));
    }
}
