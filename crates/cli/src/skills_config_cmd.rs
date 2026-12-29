//! `hermes skills config` — list and toggle per-skill enable/disable state, globally or for one
//! platform (`hermes_cli/skills_config.py::{get_disabled_skills,save_disabled_skills}`).
//!
//! Upstream's curses checklist is interactive; this CLI keeps the deterministic config half and
//! exposes explicit `--enable` / `--disable` flags for scripts and tests.

use std::path::Path;

use anyhow::Result;

pub fn run(
    profile: &Path,
    platform: Option<&str>,
    enable: &[String],
    disable: &[String],
    json: bool,
) -> Result<()> {
    for name in enable {
        hermes_tools::skills_admin::set_skill_enabled(profile, name, true, platform)?;
    }
    for name in disable {
        hermes_tools::skills_admin::set_skill_enabled(profile, name, false, platform)?;
    }
    let rows = hermes_tools::skills_list::catalog_rows(profile, platform)?;
    if json {
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    let scope = platform.unwrap_or("all platforms (global)");
    if rows.is_empty() {
        println!("No skills installed.\n");
        return Ok(());
    }
    println!("Skills for {scope}:\n");
    for row in &rows {
        let name = row
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let category = row
            .get("category")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("uncategorized");
        let enabled = row
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let description = row
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        println!(
            "  [{}] {} ({}) — {}",
            if enabled { "enabled" } else { "disabled" },
            name,
            category,
            description.chars().take(55).collect::<String>()
        );
    }
    let enabled_count = rows
        .iter()
        .filter(|row| row.get("enabled").and_then(serde_json::Value::as_bool) == Some(true))
        .count();
    let disabled_count = rows.len().saturating_sub(enabled_count);
    if enable.is_empty() && disable.is_empty() {
        println!(
            "\n{enabled_count} enabled, {disabled_count} disabled — toggle with `hermes skills config --enable <name>` / `--disable <name>` (add --platform <p> for one platform).\n"
        );
    } else {
        println!("\nSaved: {enabled_count} enabled, {disabled_count} disabled ({scope}).\n");
    }
    Ok(())
}
