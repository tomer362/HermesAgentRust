//! `hermes sessions repair-prompts` — report or clear stored system prompts degraded to a
//! reduced-toolset build.
//!
//! Ports upstream `hermes_cli/sessions_cmd.py::_cmd_repair_prompts`. Automatic repair requires
//! positive `tools[]` pin evidence, which this port does not store; a scan therefore reports
//! prompt rows without the `skill_manage` guidance as unverifiable and never changes them. An
//! explicit session id is the operator escape hatch and clears that row regardless of evidence.

use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use hermes_contracts::SessionId;
use hermes_sqlite::SessionTargetLookup;
use hermes_tools::dispatcher::SKILLS_GUIDANCE;
use serde_json::{Value, json};

pub async fn run(
    root: &Path,
    session_id: Option<String>,
    apply: bool,
    json_output: bool,
) -> Result<bool> {
    let mut findings = Vec::<Value>::new();
    let mut unverifiable = Vec::<Value>::new();

    if let Some(target) = session_id {
        let resolved = hermes_sqlite::lookup_session_target(root, &target)
            .map_err(anyhow::Error::from_boxed)
            .context("resolve session")?;
        let resolved = match resolved {
            SessionTargetLookup::Resolved(id) => id,
            SessionTargetLookup::NotFound | SessionTargetLookup::AmbiguousPrefix => {
                println!("No session matches {target:?}.");
                return Ok(false);
            }
        };
        let id: SessionId = resolved.parse().context("parse session id")?;
        let prompt = hermes_sqlite::stored_system_prompt(root.to_path_buf(), id.clone())
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("read stored system prompt")?;
        match prompt {
            Some(prompt) => findings.push(json!({
                "id": id.as_str(),
                "reason": "targeted clear",
                "prompt_chars": prompt.chars().count(),
            })),
            None => {
                if json_output {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "findings": [],
                            "unverifiable": [],
                            "apply": apply,
                            "cleared": [],
                        }))?
                    );
                } else {
                    println!(
                        "{} already has no stored prompt; nothing to clear.",
                        id.as_str()
                    );
                }
                return Ok(true);
            }
        }
    } else {
        let prompts = hermes_sqlite::stored_prompts(root)
            .map_err(anyhow::Error::from_boxed)
            .context("scan stored system prompts")?;
        for (session_id, prompt) in prompts {
            if prompt.contains(SKILLS_GUIDANCE) {
                continue;
            }
            unverifiable.push(json!({
                "id": session_id,
                "prompt_chars": prompt.chars().count(),
                "reason": "skills markers missing but the tools[] pin is unavailable or unreadable",
            }));
        }
    }

    let payload = |cleared: &[Value]| {
        json!({
            "findings": findings,
            "unverifiable": unverifiable,
            "apply": apply,
            "cleared": cleared,
        })
    };

    if findings.is_empty() {
        if json_output {
            println!("{}", serde_json::to_string_pretty(&payload(&[]))?);
        } else {
            println!("No degraded stored system prompts found.");
            if !unverifiable.is_empty() {
                println!(
                    "{} row(s) lacked enough tools[] evidence and were left unchanged.",
                    unverifiable.len()
                );
            }
        }
        return Ok(true);
    }

    if !json_output {
        for finding in &findings {
            println!(
                "  {}  ({} chars) - {}",
                finding["id"].as_str().unwrap_or_default(),
                finding["prompt_chars"].as_u64().unwrap_or_default(),
                finding["reason"].as_str().unwrap_or_default()
            );
        }
        if !unverifiable.is_empty() {
            println!(
                "\nSkipped {} unverifiable row(s) without enough tools[] evidence.",
                unverifiable.len()
            );
        }
    }

    if !apply {
        if json_output {
            println!("{}", serde_json::to_string_pretty(&payload(&[]))?);
        } else {
            println!(
                "\n{} stored prompt(s) can be repaired. Re-run with --apply to clear them; the next turn rebuilds a healthy prompt (one prefix-cache break per session).",
                findings.len()
            );
        }
        return Ok(true);
    }

    if !json_output {
        print!("Clear {} stored prompt(s)? [y/N] ", findings.len());
        io::stdout().flush()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            println!("\nAborted - nothing was changed.");
            return Ok(false);
        }
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted - nothing was changed.");
            return Ok(false);
        }
    }

    let mut cleared = Vec::new();
    for finding in &findings {
        let Some(id) = finding["id"].as_str() else {
            continue;
        };
        let id: SessionId = id.parse().context("parse session id")?;
        let changed = hermes_sqlite::clear_session_system_prompt(root.to_path_buf(), id)
            .await
            .map_err(anyhow::Error::from_boxed)
            .context("clear stored system prompt")?;
        if changed {
            cleared.push(finding["id"].clone());
        }
    }

    if json_output {
        println!("{}", serde_json::to_string_pretty(&payload(&cleared))?);
    } else {
        println!(
            "\nCleared {} stored prompt(s); the next turn for each rebuilds and persists a healthy prompt.",
            cleared.len()
        );
        println!(
            "One 'Stored system prompt ... is null' warning per repaired session is expected on that rebuild."
        );
    }
    Ok(true)
}
