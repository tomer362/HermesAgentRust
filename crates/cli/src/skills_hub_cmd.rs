//! `hermes skills search|install|uninstall|check|audit|list-modified|diff|reset|repair-official`
//! — the Skills Hub CLI slice. Remote adapters (official optional skills, GitHub, ClawHub,
//! skills.sh, direct URLs) run when endpoint overrides or `HERMES_SKILLS_HUB_REMOTE` are set, or
//! library callers inject a router; offline runs keep the local catalog/install behavior.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Value, json};

use hermes_tools::skills_hub::sources::UrlSource;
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
        if source != "all" && !source_matches(source, row_source) && !source_matches(source, "hub")
        {
            continue;
        }
        rows.push(row);
    }
    if !matches!(source, "local" | "builtin")
        && let Some(router) = skills_hub::remote::router_from_env(profile)
    {
        for meta in router.search(query, source, limit.max(1)) {
            if seen.contains(&meta.name) {
                continue;
            }
            if source != "all"
                && !source_matches(source, &meta.source)
                && !source_matches(source, "hub")
            {
                continue;
            }
            seen.insert(meta.name.clone());
            rows.push(meta.to_row());
        }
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
            "No matching skills found. Enable remote registries with HERMES_SKILLS_HUB_REMOTE=1 or endpoint overrides, or install a local skill with `hermes skills install <path>`."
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
        || (filter == "local" && matches!(source, "agent" | "local" | "create_dir" | "project"))
        || (filter == "github" && source == "github")
        || (filter == "skills-sh" && source == "skills.sh")
        || (filter == "hub"
            && matches!(
                source,
                "hub" | "github" | "clawhub" | "skills-sh" | "skills.sh" | "url"
            ))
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
    if raw.is_empty() {
        fail("skill identifier is required");
    }
    let path = Path::new(raw);
    let local_dir = if !raw.starts_with("http://") && !raw.starts_with("https://") {
        if path.is_file() && path.file_name().is_some_and(|file| file == "SKILL.md") {
            Some(path.parent().unwrap_or(path).to_path_buf())
        } else if path.is_dir() {
            Some(path.to_path_buf())
        } else {
            None
        }
    } else {
        None
    };
    if let Some(source_dir) = local_dir {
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
        return match skills_hub::install_directory(
            profile,
            &source_dir,
            category,
            name,
            force,
            "local",
            None,
        ) {
            Ok(outcome) => {
                print_outcome(outcome);
                Ok(())
            }
            Err(error) => fail(&error),
        };
    }
    // A bundled skill identifier restores the repo-shipped copy instead of fetching/rescanning
    // the same content from a hub as community trust.
    if name.is_none_or(|value| value.trim().is_empty())
        && let Some(bundled) = bundled_dir()
        && let Some(builtin) = skills_sync::ops::bundled_skill_for_install(&bundled, raw)
    {
        let result = skills_sync::ops::ensure_bundled_skill(profile, &bundled, &builtin);
        if result.get("ok") != Some(&Value::Bool(true)) {
            fail(
                result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("could not restore bundled skill"),
            );
        }
        match result.get("action").and_then(Value::as_str) {
            Some("present") => {
                let where_at = result
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|path| format!(" at {path}"))
                    .unwrap_or_default();
                println!("'{builtin}' is a built-in skill and is already available{where_at}.");
                return Ok(());
            }
            Some("hub_shadowed") => fail(
                result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("hub install shadows this built-in"),
            ),
            _ => {
                println!(
                    "Restored built-in skill: {builtin} ({})",
                    result.get("path").and_then(Value::as_str).unwrap_or("")
                );
                return Ok(());
            }
        }
    }
    let Some(router) = skills_hub::remote::router_from_env(profile) else {
        fail(
            "No local skill directory found and remote Skills Hub adapters are disabled. Set HERMES_SKILLS_HUB_REMOTE=1 (or endpoint overrides) for registry/URL installs, or pass a local skill directory path (e.g. `hermes skills install ./path/to/skill`).",
        );
    };
    let resolved_identifier = match router.resolve_identifier(raw, "all") {
        Ok(identifier) => identifier,
        Err(error) => fail(&error),
    };
    let Some((meta, mut bundle, source_id)) =
        skills_hub::resolve_bundle(&router, &resolved_identifier, None)
    else {
        fail(&format!("Could not download '{resolved_identifier}'."));
    };
    let url_unnamed = bundle.source == "url"
        && (bundle.name.trim().is_empty()
            || bundle
                .metadata
                .get("awaiting_name")
                .and_then(Value::as_bool)
                == Some(true));
    if url_unnamed {
        match name {
            Some(override_name) if UrlSource::valid_skill_name(override_name) => {
                bundle.name = override_name.trim().to_ascii_lowercase();
                if let Some(metadata) = bundle.metadata.as_object_mut() {
                    metadata.insert("awaiting_name".into(), Value::Bool(false));
                }
            }
            Some(_) => fail(
                "Invalid --name: must be a lowercase identifier (letters, digits, hyphens, underscores; starts with a letter).",
            ),
            None => fail(&format!(
                "Cannot install from URL: {}\nThe SKILL.md has no `name:` in its frontmatter, and the URL path doesn't produce a valid identifier. Retry with an explicit name: hermes skills install <url> --name <your-name>",
                resolved_identifier
            )),
        }
    }
    let mut category = category.trim().to_owned();
    if category.is_empty() && source_id == "official" {
        let bundle_identifier = if bundle.identifier.is_empty() {
            resolved_identifier.as_str()
        } else {
            bundle.identifier.as_str()
        };
        let parts: Vec<&str> = bundle_identifier.split('/').collect();
        if parts.first() == Some(&"official") && parts.len() > 2 {
            category = parts[1..parts.len() - 1].join("/");
        }
    }
    if !skip_confirm && !force {
        let source_label = meta
            .as_ref()
            .map(|meta| meta.source.clone())
            .unwrap_or_else(|| source_id.clone());
        let label = if source_id == "official" {
            "official optional skill"
        } else {
            source_label.as_str()
        };
        if !confirm(&format!("Install '{}' from {label}? [y/N]: ", bundle.name)) {
            println!("Cancelled.");
            return Ok(());
        }
    }
    match skills_hub::install_bundle(profile, &bundle, &category, name, force) {
        Ok(outcome) => {
            print_outcome(outcome);
            Ok(())
        }
        Err(error) => fail(&error),
    }
}

fn print_outcome(outcome: skills_hub::InstallOutcome) {
    if outcome.already_installed {
        println!(
            "Warning: '{}' is already installed at {}",
            outcome.name, outcome.install_path
        );
        println!("Use --force to reinstall.");
        return;
    }
    if !outcome.report.is_empty() {
        println!("{}", outcome.report);
    }
    println!("Installed: {}", outcome.install_path);
    println!("Files: {}", outcome.files.join(", "));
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

/// Backfill or restore official optional skills from the repo `optional-skills/` source.
pub fn repair_official(
    profile: &Path,
    name: &str,
    restore: bool,
    skip_confirm: bool,
) -> Result<()> {
    if restore
        && !skip_confirm
        && !confirm(&format!(
            "\nRestore official optional skill '{name}' from repo source? [y/N]: "
        ))
    {
        println!("Cancelled.");
        return Ok(());
    }
    let Some(optional_dir) = skills_sync::optional::optional_dir() else {
        println!(
            "No official optional skills directory found (set HERMES_SKILLS_HUB_OPTIONAL_SKILLS)."
        );
        return Ok(());
    };
    let result = skills_sync::optional::restore_official_optional_skill(
        profile,
        &optional_dir,
        name,
        restore,
    );
    if result.get("ok") != Some(&Value::Bool(true)) {
        println!(
            "Error: {}",
            result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("repair failed")
        );
        return Ok(());
    }
    println!(
        "{}",
        result
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Official optional skill repair complete.")
    );
    for (key, label) in [
        ("restored", "Restored"),
        ("backfilled", "Backfilled provenance"),
    ] {
        let items: Vec<&str> = result
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !items.is_empty() {
            println!("{label}: {}", items.join(", "));
        }
    }
    if let Some(backed) = result.get("backed_up").and_then(Value::as_array)
        && !backed.is_empty()
    {
        let items: Vec<&str> = backed.iter().filter_map(Value::as_str).collect();
        println!("Backed up: {}", items.join(", "));
        if let Some(dir) = result.get("backup_dir").and_then(Value::as_str) {
            if !dir.is_empty() {
                println!("Backup dir: {dir}");
            }
        }
    }
    Ok(())
}
