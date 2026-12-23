//! `hermes skills search|install|uninstall|check|audit|list-modified|diff|reset` — the local
//! Skills Hub CLI slice. Remote registry adapters are not ported; `search` covers installed
//! skills + the local hub lock and `install` accepts a local skill directory.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use hermes_tools::{
    skill_usage, skills_ast_audit, skills_guard, skills_hub, skills_sync, skills_tool::SkillsTool,
};

fn confirm(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn fail(message: &str) -> ! {
    println!("Error: {message}");
    std::process::exit(1);
}

fn bundled_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_BUNDLED_SKILLS") {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let fallback = PathBuf::from("skills");
    fallback.is_dir().then_some(fallback)
}

/// Search locally known skills: installed catalog (local/create/external) plus hub lock rows.
/// Remote registries are not ported, so this is an installed-skill search.
pub fn search(
    profile: &Path,
    query: &str,
    source: &str,
    limit: usize,
    json_output: bool,
) -> Result<()> {
    let tool = SkillsTool::new(profile);
    let listed: Value = serde_json::from_str(&tool.list(&json!({}))).unwrap_or(Value::Null);
    let query_lower = query.trim().to_lowercase();
    let mut rows: Vec<Value> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if let Some(skills) = listed.get("skills").and_then(Value::as_array) {
        for skill in skills {
            let name = skill.get("name").and_then(Value::as_str).unwrap_or("");
            let description = skill
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !query_lower.is_empty()
                && !name.to_lowercase().contains(&query_lower)
                && !description.to_lowercase().contains(&query_lower)
            {
                continue;
            }
            let provenance = skill_usage::provenance(profile, name);
            if source != "all" && !source_matches(source, provenance) {
                continue;
            }
            seen.insert(name.to_owned());
            rows.push(json!({
                "name": name,
                "description": description,
                "source": provenance,
                "trust_level": if provenance == "hub" || provenance == "bundled" { "builtin" } else { "local" },
                "identifier": name,
                "installed": true,
            }));
        }
    }
    for row in skills_hub::hub_search_rows(profile, query) {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        if seen.contains(name) {
            continue;
        }
        let row_source = row.get("source").and_then(Value::as_str).unwrap_or("hub");
        if source != "all"
            && !source_matches(source, row_source)
            && source_matches(source, "hub") == false
        {
            continue;
        }
        rows.push(row);
    }
    rows.truncate(limit.max(1));
    if json_output {
        println!(
            "{}",
            serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_owned())
        );
        return Ok(());
    }
    if rows.is_empty() {
        println!(
            "No matching installed skills. Remote hub registry search is not ported; install a local skill with `hermes skills install <path>`."
        );
        return Ok(());
    }
    println!(
        "{:<32} {:<10} {:<10} Description",
        "Name", "Source", "Trust"
    );
    for row in rows {
        let name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let row_source = row.get("source").and_then(Value::as_str).unwrap_or("");
        let trust = row.get("trust_level").and_then(Value::as_str).unwrap_or("");
        let description = row.get("description").and_then(Value::as_str).unwrap_or("");
        println!(
            "{:<32} {:<10} {:<10} {}",
            name,
            row_source,
            trust,
            description.chars().take(60).collect::<String>()
        );
    }
    Ok(())
}

fn source_matches(filter: &str, source: &str) -> bool {
    filter == "all"
        || filter == source
        || (filter == "local" && source == "agent")
        || (filter == "github" && source == "github")
        || (filter == "official" && matches!(source, "bundled" | "hub" | "official"))
}

pub fn install(
    profile: &Path,
    identifier: &str,
    category: &str,
    name: Option<&str>,
    force: bool,
    skip_confirm: bool,
) -> Result<()> {
    let raw = identifier.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        fail(
            "direct URL installs are not ported (SSRF-guarded HTTP fetch adapters are unavailable). Download the skill and pass a local directory path instead.",
        );
    }
    let path = Path::new(raw);
    let source_dir = if path.is_file() && path.file_name().is_some_and(|file| file == "SKILL.md") {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    if !source_dir.is_dir() {
        fail(&format!(
            "No local skill directory at '{raw}'. Remote registry adapters are not ported; pass a local skill directory path (e.g. `hermes skills install ./path/to/skill`)."
        ));
    }
    if !skip_confirm
        && !force
        && !confirm(&format!(
            "Install skill from {}? [y/N]: ",
            source_dir.display()
        ))
    {
        println!("Cancelled.");
        return Ok(());
    }
    match skills_hub::install_directory(profile, source_dir, category, name, force, "local", None) {
        Ok(outcome) => {
            if outcome.already_installed {
                println!(
                    "Warning: '{}' is already installed at {}",
                    outcome.name, outcome.install_path
                );
                println!("Use --force to reinstall.");
                return Ok(());
            }
            if !outcome.report.is_empty() {
                println!("{}", outcome.report);
            }
            println!("Installed: {}", outcome.install_path);
            println!("Files: {}", outcome.files.join(", "));
            Ok(())
        }
        Err(error) => fail(&error),
    }
}

pub fn uninstall(profile: &Path, name: &str, skip_confirm: bool) -> Result<()> {
    if !skip_confirm && !confirm(&format!("\nUninstall '{name}'? [y/N]: ")) {
        println!("Cancelled.");
        return Ok(());
    }
    let (ok, message) = skills_hub::uninstall_skill(profile, name);
    if ok {
        println!("{message}");
        Ok(())
    } else {
        fail(&message);
    }
}

pub fn check(profile: &Path, name: Option<&str>) -> Result<()> {
    let rows = skills_hub::check_for_skill_updates(profile, name);
    if rows.is_empty() {
        println!("No hub-installed skills to check.");
        return Ok(());
    }
    println!("{:<32} {:<12} Status", "Name", "Source");
    let mut updates = 0;
    let mut orphaned = Vec::new();
    for row in &rows {
        let skill_name = row.get("name").and_then(Value::as_str).unwrap_or("");
        let source = row.get("source").and_then(Value::as_str).unwrap_or("");
        let status = row.get("status").and_then(Value::as_str).unwrap_or("");
        if status == "update_available" {
            updates += 1;
        }
        if status == "orphaned" {
            orphaned.push(skill_name.to_owned());
        }
        println!("{skill_name:<32} {source:<12} {status}");
    }
    println!(
        "{updates} update(s) available across {} checked skill(s)",
        rows.len()
    );
    if !orphaned.is_empty() {
        println!(
            "Orphaned: {} — lock-file entries whose local directory is missing; remove the stale entry with `hermes skills uninstall <name>`",
            orphaned.join(", ")
        );
    }
    Ok(())
}

pub fn audit(profile: &Path, name: Option<&str>, deep: bool) -> Result<()> {
    let targets = match skills_hub::audit_targets(profile, name) {
        Ok(targets) => targets,
        Err(error) => fail(&error),
    };
    if targets.is_empty() {
        println!("No hub-installed skills to audit.");
        return Ok(());
    }
    println!("\nAuditing {} skill(s)...\n", targets.len());
    for (skill_name, path, entry) in targets {
        let Some(path) = path else {
            println!(
                "Warning: {skill_name} — path missing: {}",
                entry
                    .get("install_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            );
            continue;
        };
        let identifier = entry
            .get("identifier")
            .and_then(Value::as_str)
            .unwrap_or("");
        let source = if identifier.is_empty() {
            entry.get("source").and_then(Value::as_str).unwrap_or("hub")
        } else {
            identifier
        };
        let result = skills_guard::scan_skill(&path, source, None, None);
        println!("{}", skills_guard::format_scan_report(&result));
        if deep {
            let findings = skills_ast_audit::ast_scan_path(&path);
            println!(
                "{}",
                skills_ast_audit::format_ast_report(&findings, &skill_name)
            );
        }
        println!();
    }
    Ok(())
}

pub fn list_modified(profile: &Path, json: bool) -> Result<()> {
    let Some(bundled) = bundled_dir() else {
        if json {
            println!("[]");
        } else {
            println!("No user-modified bundled skills — everything tracks upstream.");
        }
        return Ok(());
    };
    let modified = skills_sync::list_user_modified(profile, &bundled);
    if json {
        let names: Vec<Value> = modified
            .iter()
            .filter_map(|row| row.get("name").cloned())
            .collect();
        println!(
            "{}",
            serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned())
        );
        return Ok(());
    }
    if modified.is_empty() {
        println!("No user-modified bundled skills — everything tracks upstream.");
        return Ok(());
    }
    println!(
        "\n{} user-modified bundled skill(s) (kept as-is by `hermes update`):",
        modified.len()
    );
    for row in modified {
        if let Some(name) = row.get("name").and_then(Value::as_str) {
            println!("  ~ {name}");
        }
    }
    Ok(())
}

pub fn diff(profile: &Path, name: &str) -> Result<()> {
    let Some(bundled) = bundled_dir() else {
        println!("No bundled skill source directory configured (set HERMES_BUNDLED_SKILLS).");
        return Ok(());
    };
    let result = skills_sync::diff_bundled_skill(profile, &bundled, name);
    if result.get("ok") != Some(&Value::Bool(true)) {
        println!(
            "{}",
            result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("diff failed")
        );
        return Ok(());
    }
    if result.get("modified") != Some(&Value::Bool(true)) {
        println!("'{name}' matches the bundled version.");
        return Ok(());
    }
    for diff in result
        .get("diffs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(text) = diff.get("diff").and_then(Value::as_str) {
            println!("{text}");
        }
    }
    Ok(())
}

pub fn reset(profile: &Path, name: &str, restore: bool, skip_confirm: bool) -> Result<()> {
    let Some(bundled) = bundled_dir() else {
        println!("No bundled skill source directory configured (set HERMES_BUNDLED_SKILLS).");
        return Ok(());
    };
    if restore
        && !skip_confirm
        && !confirm(&format!("\nRestore '{name}' from bundled source? [y/N]: "))
    {
        println!("Cancelled.");
        return Ok(());
    }
    let (ok, _action, message) = skills_sync::reset_bundled_skill(profile, &bundled, name, restore);
    if ok {
        println!("{message}");
        Ok(())
    } else {
        fail(&message);
    }
}
