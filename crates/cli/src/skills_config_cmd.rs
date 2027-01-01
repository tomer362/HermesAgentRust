//! `hermes skills config` — list and toggle per-skill enable/disable state, globally or for one
//! platform (`hermes_cli/skills_config.py::{get_disabled_skills,save_disabled_skills}`).
//!
//! Upstream's curses checklist is interactive; this CLI keeps the deterministic config half,
//! exposes explicit `--enable` / `--disable` / `--enable-category` / `--disable-category` flags
//! for scripts and tests, and provides a numbered text checklist behind `--interactive` for TTY
//! parity without a curses dependency.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Result, bail};

use crate::prompt::Console;

fn category_of(row: &serde_json::Value) -> String {
    row.get("category")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|category| !category.is_empty())
        .unwrap_or("uncategorized")
        .to_owned()
}

fn row_name(row: &serde_json::Value) -> &str {
    row.get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

fn row_enabled(row: &serde_json::Value) -> bool {
    row.get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}

fn category_skills(rows: &[serde_json::Value], category: &str) -> Result<Vec<String>> {
    let names: Vec<String> = rows
        .iter()
        .filter(|row| category_of(row) == category)
        .map(|row| row_name(row).to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        bail!("no skills found in category '{category}'");
    }
    Ok(names)
}

fn platform_label(platform: Option<&str>) -> String {
    platform
        .map(|platform| platform.to_owned())
        .unwrap_or_else(|| "all platforms (global)".to_owned())
}

/// Numbered text checklist: prints `[x] N. label` rows and reads a comma/space-separated list of
/// numbers to toggle; blank keeps the current selection, `q` cancels (`None`), invalid input
/// re-prompts. Shared by individual-skill and category modes.
fn checklist_toggle(
    console: &mut Console<'_>,
    title: &str,
    labels: &[String],
    selected: &BTreeSet<usize>,
) -> Option<BTreeSet<usize>> {
    let current = selected.clone();
    loop {
        console.line(title);
        for (index, label) in labels.iter().enumerate() {
            console.line(format!(
                "  [{}] {:>2}. {}",
                if current.contains(&index) { "x" } else { " " },
                index + 1,
                label
            ));
        }
        let answer = console.ask("Toggle [numbers, blank = keep, q = cancel]: ")?;
        let trimmed = answer.trim().to_lowercase();
        if trimmed == "q" || trimmed == "cancel" {
            return None;
        }
        if trimmed.is_empty() {
            return Some(current);
        }
        let mut next = current.clone();
        let mut valid = true;
        for token in trimmed
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .filter(|token| !token.is_empty())
        {
            match token.parse::<usize>() {
                Ok(number) if (1..=labels.len()).contains(&number) => {
                    let index = number - 1;
                    if !next.insert(index) {
                        next.remove(&index);
                    }
                }
                _ => {
                    console.line(format!("Please enter numbers 1-{}", labels.len()));
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            return Some(next);
        }
    }
}

fn run_interactive_with(
    profile: &Path,
    platform: Option<&str>,
    console: &mut Console<'_>,
) -> Result<()> {
    let mut platform = platform.map(str::to_owned);
    if platform.is_none() {
        let mut keys: Vec<Option<String>> = vec![None];
        keys.extend(
            hermes_config::profile_channels::PLATFORM_IDS
                .iter()
                .filter(|id| **id != "api_server")
                .map(|id| Some((*id).to_owned())),
        );
        let rows: Vec<String> = keys
            .iter()
            .map(|key| match key {
                None => "All platforms (global default)".to_owned(),
                Some(platform) => platform.clone(),
            })
            .collect();
        let Some(index) = console.choose("Configure skills for:", &rows, 0) else {
            return Ok(());
        };
        platform = keys.get(index).cloned().flatten();
    }
    let rows = hermes_tools::skills_list::catalog_rows(profile, platform.as_deref())?;
    if rows.is_empty() {
        console.line("No skills installed.");
        return Ok(());
    }
    let label = platform_label(platform.as_deref());
    console.line(format!("Configure for: {label}\n"));
    let Some(mode) = console.choose(
        "Mode:",
        &[
            "Toggle individual skills".to_owned(),
            "Toggle by category".to_owned(),
        ],
        0,
    ) else {
        return Ok(());
    };
    let disabled: BTreeSet<String> = rows
        .iter()
        .filter(|row| !row_enabled(row))
        .map(|row| row_name(row).to_owned())
        .collect();
    let new_disabled: BTreeSet<String> = if mode == 1 {
        let mut categories: Vec<String> = rows.iter().map(category_of).collect();
        categories.sort();
        categories.dedup();
        let labels: Vec<String> = categories
            .iter()
            .map(|category| {
                let count = rows
                    .iter()
                    .filter(|row| category_of(row) == *category)
                    .count();
                format!("{category} ({count} skills)")
            })
            .collect();
        let selected: BTreeSet<usize> = categories
            .iter()
            .enumerate()
            .filter(|(_, category)| {
                !rows
                    .iter()
                    .filter(|row| category_of(row) == **category)
                    .all(|row| disabled.contains(row_name(row)))
            })
            .map(|(index, _)| index)
            .collect();
        let Some(chosen) = checklist_toggle(
            console,
            "Categories — toggle entire categories",
            &labels,
            &selected,
        ) else {
            console.line("No changes.");
            return Ok(());
        };
        let mut desired = BTreeSet::new();
        for (index, category) in categories.iter().enumerate() {
            let names: Vec<String> = rows
                .iter()
                .filter(|row| category_of(row) == *category)
                .map(|row| row_name(row).to_owned())
                .filter(|name| name != "hermes-agent")
                .collect();
            if chosen.contains(&index) {
                desired.retain(|name| !names.contains(name));
            } else {
                desired.extend(names);
            }
        }
        desired
    } else {
        let labels: Vec<String> = rows
            .iter()
            .map(|row| {
                let description = row
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                format!(
                    "{}  ({})  —  {}",
                    row_name(row),
                    category_of(row),
                    description.chars().take(55).collect::<String>()
                )
            })
            .collect();
        let selected: BTreeSet<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row_enabled(row))
            .map(|(index, _)| index)
            .collect();
        let Some(chosen) =
            checklist_toggle(console, &format!("Skills for {label}"), &labels, &selected)
        else {
            console.line("No changes.");
            return Ok(());
        };
        rows.iter()
            .enumerate()
            .filter(|(index, _)| !chosen.contains(index))
            .map(|(_, row)| row_name(row).to_owned())
            .filter(|name| name != "hermes-agent")
            .collect()
    };
    if new_disabled == disabled {
        console.line("No changes.");
        return Ok(());
    }
    for row in &rows {
        let name = row_name(row);
        if name == "hermes-agent" {
            continue;
        }
        let was_enabled = !disabled.contains(name);
        let now_enabled = !new_disabled.contains(name);
        if was_enabled != now_enabled {
            hermes_tools::skills_admin::set_skill_enabled(
                profile,
                name,
                now_enabled,
                platform.as_deref(),
            )?;
        }
    }
    let enabled_count = rows
        .iter()
        .filter(|row| !new_disabled.contains(row_name(row)))
        .count();
    console.line(format!(
        "✓ Saved: {enabled_count} enabled, {} disabled ({label}).",
        new_disabled.len()
    ));
    Ok(())
}

/// Structured options for `hermes skills config` (flags/list and interactive checklist).
pub struct ConfigRequest<'a> {
    pub platform: Option<&'a str>,
    pub enable: &'a [String],
    pub disable: &'a [String],
    pub enable_category: &'a [String],
    pub disable_category: &'a [String],
    pub interactive: bool,
    pub json: bool,
}

pub fn run(profile: &Path, request: ConfigRequest<'_>) -> Result<()> {
    let ConfigRequest {
        platform,
        enable,
        disable,
        enable_category,
        disable_category,
        interactive,
        json,
    } = request;
    let initial_rows = hermes_tools::skills_list::catalog_rows(profile, platform)?;
    for name in enable {
        hermes_tools::skills_admin::set_skill_enabled(profile, name, true, platform)?;
    }
    for name in disable {
        hermes_tools::skills_admin::set_skill_enabled(profile, name, false, platform)?;
    }
    for category in enable_category {
        for name in category_skills(&initial_rows, category)? {
            hermes_tools::skills_admin::set_skill_enabled(profile, &name, true, platform)?;
        }
    }
    for category in disable_category {
        for name in category_skills(&initial_rows, category)? {
            if name == "hermes-agent" {
                continue;
            }
            hermes_tools::skills_admin::set_skill_enabled(profile, &name, false, platform)?;
        }
    }
    if interactive {
        let mut console = Console::stdio();
        return run_interactive_with(profile, platform, &mut console);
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
        let name = row_name(row);
        let category = category_of(row);
        let enabled = row_enabled(row);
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
    let toggled = !enable.is_empty()
        || !disable.is_empty()
        || !enable_category.is_empty()
        || !disable_category.is_empty();
    if !toggled {
        println!(
            "\n{enabled_count} enabled, {disabled_count} disabled — toggle with `hermes skills config --enable <name>` / `--disable <name>` (or `--enable-category`/`--disable-category`, `--interactive`, `--platform <p>`).\n"
        );
    } else {
        println!("\nSaved: {enabled_count} enabled, {disabled_count} disabled ({scope}).\n");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn seed(profile: &Path) {
        for (rel, name, description) in [
            ("ops/alpha", "alpha", "Alpha body."),
            ("ops/beta", "beta", "Beta body."),
            ("misc/gamma", "gamma", "Gamma body."),
            ("ops/hermes-agent", "hermes-agent", "Guide."),
        ] {
            let dir = profile.join("skills").join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: Use when testing {name}. {description}\n---\n# {name}\nBody.\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    }

    fn scripted_console(input: &'static str) -> Console<'static> {
        Console::from_parts(
            Box::new(Cursor::new(input.as_bytes())),
            Box::new(Vec::new()),
        )
    }

    #[test]
    fn interactive_individual_checklist_toggles_selected_skill_and_preserves_essential() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        seed(profile);
        // rows sort by (category, name): gamma, alpha, beta, hermes-agent. Mode 1; toggle
        // row 2 (alpha) and row 4 (hermes-agent — essential stays enabled).
        let mut console = scripted_console("1\n2,4\n");
        run_interactive_with(profile, Some("telegram"), &mut console).unwrap();
        let rows = hermes_tools::skills_list::catalog_rows(profile, Some("telegram")).unwrap();
        let enabled = |name: &str| {
            rows.iter().find(|row| row["name"] == name).unwrap()["enabled"]
                .as_bool()
                .unwrap()
        };
        assert!(!enabled("alpha"));
        assert!(enabled("beta"));
        assert!(enabled("gamma"));
        assert!(enabled("hermes-agent"));
        let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
        assert!(config.contains("platform_disabled"), "{config}");
        assert!(config.contains("telegram"), "{config}");
    }

    #[test]
    fn interactive_category_checklist_disables_entire_category_except_essential() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        seed(profile);
        // mode 2 (categories sorted: misc, ops); toggle category 2 (ops) off.
        let mut console = scripted_console("2\n2\n");
        run_interactive_with(profile, Some("telegram"), &mut console).unwrap();
        let rows = hermes_tools::skills_list::catalog_rows(profile, Some("telegram")).unwrap();
        let enabled = |name: &str| {
            rows.iter().find(|row| row["name"] == name).unwrap()["enabled"]
                .as_bool()
                .unwrap()
        };
        assert!(!enabled("alpha"));
        assert!(!enabled("beta"));
        assert!(enabled("gamma"));
        assert!(enabled("hermes-agent"));
    }

    #[test]
    fn checklist_toggle_reprompts_invalid_and_cancels_on_q() {
        let mut console = scripted_console("9\nq\n");
        let labels = vec!["one".to_owned(), "two".to_owned()];
        let selected = BTreeSet::from([0usize]);
        assert!(checklist_toggle(&mut console, "Title", &labels, &selected).is_none());
        let mut console = scripted_console("\n");
        assert_eq!(
            checklist_toggle(&mut console, "Title", &labels, &selected),
            Some(selected)
        );
    }
}
