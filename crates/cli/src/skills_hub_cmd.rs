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
    skill_usage, skills_ast_audit, skills_guard, skills_hub, skills_list, skills_sync,
    skills_tool::SkillsTool,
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
    hermes_config::skills::bundled_skills_dir()
}

/// Search locally known skills (installed catalog plus hub lock rows) and, when configured,
/// merged remote registry rows from the source router.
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
    let provider_filter = skills_hub::remote::HubRouter::provider_filter_of(source).is_some();
    if !provider_filter && let Some(skills) = listed.get("skills").and_then(Value::as_array) {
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
    if !provider_filter {
        for row in skills_hub::hub_search_rows(profile, query) {
            let name = row.get("name").and_then(Value::as_str).unwrap_or("");
            if seen.contains(name) {
                continue;
            }
            let row_source = row.get("source").and_then(Value::as_str).unwrap_or("hub");
            if source != "all"
                && !source_matches(source, row_source)
                && !source_matches(source, "hub")
            {
                continue;
            }
            rows.push(row);
        }
    }
    if !matches!(source, "local" | "builtin")
        && let Some(router) = skills_hub::remote::router_from_env(profile)
    {
        for meta in router.search(query, source, limit.max(1)) {
            if seen.contains(&meta.name) {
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
        || (filter == "skills-sh" && matches!(source, "skills.sh" | "skills-sh"))
        || (filter == "skills.sh" && matches!(source, "skills.sh" | "skills-sh"))
        || (filter == "browse.sh" && source == "browse-sh")
        || (filter == "hub"
            && matches!(
                source,
                "hub"
                    | "github"
                    | "clawhub"
                    | "skills-sh"
                    | "skills.sh"
                    | "url"
                    | "hermes-index"
                    | "well-known"
                    | "lobehub"
                    | "browse-sh"
            ))
        || (filter == "official" && matches!(source, "bundled" | "hub" | "official"))
}

const EXTRA_META_LABELS: [(&str, &str); 7] = [
    ("repo_url", "Repo"),
    ("detail_url", "Detail Page"),
    ("index_url", "Index"),
    ("endpoint", "Endpoint"),
    ("install_command", "Install Command"),
    ("installs", "Installs"),
    ("weekly_installs", "Weekly Installs"),
];

fn extra_metadata_lines(extra: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut lines = Vec::new();
    for (key, label) in EXTRA_META_LABELS {
        let Some(value) = extra.get(key) else {
            continue;
        };
        match value {
            Value::String(text) if text.is_empty() => continue,
            Value::Array(items) if items.is_empty() => continue,
            Value::Object(map) if map.is_empty() => continue,
            Value::Null => continue,
            other => lines.push(format!("{label}: {}", value_display(other))),
        }
    }
    if let Some(security) = extra.get("security_audits").and_then(Value::as_object)
        && !security.is_empty()
    {
        let mut entries: Vec<&String> = security.keys().collect();
        entries.sort();
        let joined = entries
            .into_iter()
            .map(|key| {
                format!(
                    "{key}={}",
                    security.get(key).map(value_display).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Security: {joined}"));
    }
    lines
}

fn value_display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn skill_md_preview(bundle: &skills_hub::SkillBundle) -> Option<String> {
    let bytes = bundle.files.get("SKILL.md")?;
    let content = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = content.lines().collect();
    let more = lines
        .len()
        .checked_sub(50)
        .filter(|extra| *extra > 0)
        .map(|extra| format!("\n\n... ({extra} more lines)"))
        .unwrap_or_default();
    Some(format!(
        "{}{more}",
        lines
            .iter()
            .take(50)
            .copied()
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// `hermes skills inspect <identifier>`: local installed skill first, otherwise resolve the
/// identifier against the configured remote registries (when enabled) and preview metadata +
/// the bounded first-50-lines SKILL.md preview (upstream `do_inspect` / `inspect_skill`).
pub fn inspect(profile: &Path, identifier: &str, json: bool) -> Result<()> {
    match skills_list::inspect(profile, identifier, json) {
        Ok(()) => Ok(()),
        Err(local_error) => {
            let message = format!("{local_error:#}");
            if !message.contains("no profile-local skill") {
                return Err(local_error);
            }
            let Some(router) = skills_hub::remote::router_from_env(profile) else {
                return Err(local_error);
            };
            let raw = identifier.trim();
            let resolved = if raw.starts_with("http://")
                || raw.starts_with("https://")
                || raw.contains('/')
                || raw.starts_with("well-known:")
            {
                raw.to_owned()
            } else {
                router
                    .resolve_identifier(raw, "all")
                    .unwrap_or_else(|_| raw.to_owned())
            };
            let meta = router.inspect(&resolved, None);
            let bundle = router.fetch(&resolved, None);
            let Some(meta) = meta.or_else(|| {
                bundle.as_ref().map(|bundle| skills_hub::SkillMeta {
                    name: if bundle.name.is_empty() {
                        resolved.rsplit('/').next().unwrap_or(&resolved).to_owned()
                    } else {
                        bundle.name.clone()
                    },
                    description: String::new(),
                    source: bundle.source.clone(),
                    identifier: bundle.identifier.clone(),
                    trust_level: bundle.trust_level.clone(),
                    repo: None,
                    path: None,
                    tags: Vec::new(),
                    extra: Default::default(),
                })
            }) else {
                return Err(local_error);
            };
            let preview = bundle.as_ref().and_then(skill_md_preview);
            if json {
                let mut payload = serde_json::json!({
                    "name": meta.name,
                    "description": meta.description,
                    "source": meta.source,
                    "trust_level": meta.trust_level,
                    "identifier": meta.identifier,
                    "tags": meta.tags,
                    "extra": meta.extra,
                });
                if let Some(repo) = &meta.repo {
                    payload["repo"] = json!(repo);
                }
                if let Some(path) = &meta.path {
                    payload["path"] = json!(path);
                }
                if let Some(preview) = &preview {
                    payload["skill_md_preview"] = json!(preview);
                }
                println!(
                    "{}",
                    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
                );
                return Ok(());
            }
            println!("Skill: {}", meta.name);
            println!("Description: {}", meta.description);
            println!("Source: {}", meta.source);
            println!("Trust: {}", meta.trust_level);
            println!("Identifier: {}", meta.identifier);
            if !meta.tags.is_empty() {
                println!("Tags: {}", meta.tags.join(", "));
            }
            for line in extra_metadata_lines(&meta.extra) {
                println!("{line}");
            }
            if let Some(preview) = preview {
                println!("\nSKILL.md Preview:\n{preview}\n\nhermes skills install <id> to install");
            }
            Ok(())
        }
    }
}

pub fn install(
    profile: &Path,
    identifier: &str,
    category: &str,
    name: Option<&str>,
    force: bool,
    skip_confirm: bool,
) -> Result<()> {
    match install_inner(profile, identifier, category, name, force, skip_confirm) {
        Ok(()) => Ok(()),
        Err(error) => fail(&error),
    }
}

/// Classify a failed bundle fetch like upstream `_print_fetch_failure`: a stale index entry when
/// metadata exists and no auth/rate-limit issue explains the miss, otherwise a generic failure
/// with the rejected-credential / GitHub rate-limit hints.
fn fetch_failure_message(
    profile: &Path,
    router: &skills_hub::HubRouter,
    identifier: &str,
    source_id: Option<&str>,
) -> String {
    let rejected = router.rejected_credentials();
    let rate_limited = router.is_rate_limited();
    if rejected.is_empty()
        && !rate_limited
        && let Some((_, source)) = router.inspect_with_source(identifier, source_id)
    {
        return format!(
            "'{identifier}' is listed in the {source} index, but its files no longer exist upstream.\nStale index entry: the skill was likely renamed or removed by its author. Try `hermes skills search` for an alternative."
        );
    }
    let mut message = format!("Could not download '{identifier}'.");
    if !rejected.is_empty() {
        message.push_str(&format!(
            "\nHint: GitHub rejected {} (401 Bad credentials). Replace or remove the token in {}/.env, or re-run `gh auth login`.",
            rejected.join(" and "),
            profile.display()
        ));
    }
    if rate_limited {
        message.push_str(
            "\nHint: GitHub API rate limit exhausted (unauthenticated: 60 requests/hour).\nSet GITHUB_TOKEN in your .env or install the gh CLI and run `gh auth login` to raise the limit to 5,000/hr.",
        );
    }
    message
}

fn install_inner(
    profile: &Path,
    identifier: &str,
    category: &str,
    name: Option<&str>,
    force: bool,
    skip_confirm: bool,
) -> std::result::Result<(), String> {
    let raw = identifier.trim();
    if raw.is_empty() {
        return Err("skill identifier is required".to_owned());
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
            Err(error) => Err(error),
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
            return Err(result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("could not restore bundled skill")
                .to_owned());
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
            Some("hub_shadowed") => {
                return Err(result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("hub install shadows this built-in")
                    .to_owned());
            }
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
        return Err(
            "No local skill directory found and remote Skills Hub adapters are disabled. Set HERMES_SKILLS_HUB_REMOTE=1 (or endpoint overrides) for registry/URL installs, or pass a local skill directory path (e.g. `hermes skills install ./path/to/skill`).".to_owned(),
        );
    };
    let resolved_identifier = router.resolve_identifier(raw, "all")?;
    let Some((meta, mut bundle, source_id)) =
        skills_hub::resolve_bundle(&router, &resolved_identifier, None)
    else {
        return Err(fetch_failure_message(
            profile,
            &router,
            &resolved_identifier,
            None,
        ));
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
            Some(_) => {
                return Err(
                    "Invalid --name: must be a lowercase identifier (letters, digits, hyphens, underscores; starts with a letter).".to_owned(),
                );
            }
            None => {
                return Err(format!(
                    "Cannot install from URL: {}\nThe SKILL.md has no `name:` in its frontmatter, and the URL path doesn't produce a valid identifier. Retry with an explicit name: hermes skills install <url> --name <your-name>",
                    resolved_identifier
                ));
            }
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
        Err(error) => Err(error),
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
    if let Some(provenance) = outcome.scan_provenance.as_object()
        && !provenance.is_empty()
    {
        let fresh = provenance.get("fresh").and_then(Value::as_bool) == Some(true);
        println!(
            "Scan provenance: {}; scanner {}; hash {}",
            if fresh { "fresh" } else { "cached" },
            provenance
                .get("scanner_version")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            provenance
                .get("bundle_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
        );
        let rules = provenance
            .get("rules")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|rules| !rules.is_empty())
            .unwrap_or_else(|| "none".to_owned());
        println!(
            "Source: {}; scanned {}; rules: {}",
            provenance
                .get("source_url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
                .unwrap_or("(unknown)"),
            provenance
                .get("scanned_at")
                .and_then(Value::as_str)
                .unwrap_or("(unknown)"),
            rules
        );
        if provenance
            .get("secrets_findings")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            println!(
                "Possible credentials detected above. Review the flagged lines before using this skill."
            );
        }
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

fn has_local_edits(profile: &Path, skill_name: &str) -> bool {
    let recorded = skills_hub::get_installed(profile, skill_name)
        .and_then(|entry| {
            entry
                .get("content_hash")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if recorded.is_empty() {
        return false;
    }
    let Ok(targets) = skills_hub::audit_targets(profile, Some(skill_name)) else {
        return false;
    };
    targets
        .into_iter()
        .next()
        .and_then(|(_, path, _)| path)
        .is_some_and(|path| skills_guard::content_hash(&path) != recorded)
}

/// `hermes skills update [name] [--force]` (upstream `do_update`): fetch each installed skill
/// reporting `update_available` pinned to its recorded source registry and re-run the scan gate.
/// Skills edited locally are skipped unless `--force`; `--force` only overwrites local edits and
/// never overrides the scan decision.
pub fn update(profile: &Path, name: Option<&str>, force: bool) -> Result<()> {
    let Some(router) = skills_hub::remote::router_from_env(profile) else {
        fail(
            "Remote Skills Hub adapters are disabled. Set HERMES_SKILLS_HUB_REMOTE=1 (or endpoint overrides) to update hub-installed skills.",
        );
    };
    let rows = skills_hub::check_for_skill_updates_with(profile, name, &router);
    let updates: Vec<Value> = rows
        .into_iter()
        .filter(|row| row.get("status").and_then(Value::as_str) == Some("update_available"))
        .collect();
    if updates.is_empty() {
        println!("No updates available.");
        return Ok(());
    }
    let mut skipped_local: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for row in &updates {
        let skill_name = row
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let identifier = row
            .get("identifier")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let source = row
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(installed) = skills_hub::get_installed(profile, &skill_name) else {
            failed.push(skill_name);
            continue;
        };
        let install_path = installed
            .get("install_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let category = install_path
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .unwrap_or("");
        if !force && has_local_edits(profile, &skill_name) {
            println!(
                "Skipping: {skill_name} — you have local edits (update would overwrite them)."
            );
            skipped_local.push(skill_name);
            continue;
        }
        println!("Updating: {skill_name}");
        let source_id = Some(source.as_str()).filter(|value| !value.is_empty());
        let Some(bundle) = router.fetch(&identifier, source_id) else {
            println!(
                "Error: {}",
                fetch_failure_message(profile, &router, &identifier, source_id)
            );
            failed.push(skill_name);
            continue;
        };
        match skills_hub::reinstall_bundle(profile, &bundle, category, Some(&skill_name)) {
            Ok(outcome) => {
                println!("{}", outcome.report.lines().last().unwrap_or("Installed"));
                println!("Updated: {}", outcome.install_path);
                if !outcome.source_url.is_empty() {
                    println!("Source: {}", outcome.source_url);
                }
            }
            Err(error) => {
                println!("Not updated: {skill_name} — {error}");
                failed.push(skill_name);
            }
        }
    }
    let updated = updates
        .len()
        .saturating_sub(skipped_local.len() + failed.len());
    if updated > 0 {
        println!("Updated {updated} skill(s).");
    }
    if !skipped_local.is_empty() {
        skipped_local.sort();
        println!(
            "{} skill(s) kept your local edits: {}.",
            skipped_local.len(),
            skipped_local.join(", ")
        );
        println!("Overwrite with: hermes skills update <name> --force");
    }
    if !failed.is_empty() {
        failed.sort();
        fail(&format!(
            "Not updated: {} (see the messages above).",
            failed.join(", ")
        ));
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
        let source = skills_hub::untrusted_scan_source(
            source,
            entry.get("source").and_then(Value::as_str).unwrap_or(""),
        );
        let result = skills_guard::scan_skill(&path, &source, None, None);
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

/// `hermes skills browse` — paginated browse across configured Skills Hub registries,
/// official entries first (upstream `do_browse` / `browse_skills`).
pub fn browse(profile: &Path, page: usize, size: usize, source: &str) -> Result<()> {
    let Some(router) = skills_hub::remote::router_from_env(profile) else {
        println!("No skills found in the Skills Hub.");
        println!(
            "Remote registries are disabled. Set HERMES_SKILLS_HUB_REMOTE=1 (or endpoint overrides) to browse."
        );
        return Ok(());
    };
    let result = router.browse(source, page, size);
    if result.total == 0 {
        if skills_hub::remote::HubRouter::provider_filter_of(source).is_some() {
            println!("No skills found for provider '{source}'.\n");
        } else {
            println!("No skills found in the Skills Hub.\n");
        }
        return Ok(());
    }
    let source_label = if source == "all" {
        "all sources"
    } else {
        source
    };
    let loaded_label = if result.timed_out.is_empty() {
        format!("{} skills loaded", result.total)
    } else {
        format!(
            "{} skills loaded, {} source(s) still loading",
            result.total,
            result.timed_out.len()
        )
    };
    println!(
        "\nSkills Hub — Browse — {source_label}  ({loaded_label}, page {}/{})\n",
        result.page, result.total_pages
    );
    let official_count = result.source_counts.get("official").copied().unwrap_or(0);
    if official_count > 0 && result.page == 1 {
        println!("★ {official_count} official optional skill(s) from Nous Research\n");
    }
    println!(
        "{:<4} {:<22} {:<44} {:<12} {:<10} Identifier",
        "#", "Name", "Description", "Source", "Trust"
    );
    let start = (result.page - 1) * size.clamp(1, 100);
    for (offset, meta) in result.items.iter().enumerate() {
        let display_source = if meta.source == "github" {
            meta.extra
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(meta.source.as_str())
        } else {
            meta.source.as_str()
        };
        let trust = if meta.source == "official" {
            "★ official"
        } else {
            meta.trust_level.as_str()
        };
        let description: String = meta.description.chars().take(44).collect();
        println!(
            "{:<4} {:<22} {:<44} {:<12} {:<10} {}",
            start + offset + 1,
            meta.name.chars().take(22).collect::<String>(),
            description,
            display_source,
            trust,
            meta.identifier
        );
    }
    let mut nav = Vec::new();
    if result.page > 1 {
        nav.push(format!("--page {} ← prev", result.page - 1));
    }
    if result.page < result.total_pages {
        nav.push(format!("--page {} → next", result.page + 1));
    }
    if !nav.is_empty() {
        println!("  {}", nav.join(" | "));
    }
    if source == "all" && !result.source_counts.is_empty() {
        let counts: Vec<String> = result
            .source_counts
            .iter()
            .map(|(id, count)| format!("{id}: {count}"))
            .collect();
        println!("  Sources: {}", counts.join(", "));
    }
    if !result.timed_out.is_empty() {
        println!(
            "  ⚡ Slow sources skipped: {} — run again for cached results",
            result.timed_out.join(", ")
        );
    }
    println!(
        "Tip: 'hermes skills inspect <identifier>' to preview, 'hermes skills install <identifier>' to install, 'hermes skills search <query>' to search deeper\n"
    );
    Ok(())
}

type PublishPrompt<'a> = dyn FnMut(&str) -> Option<String> + 'a;

/// Prompt for a GitHub token when the ambient credential chain is anonymous. Returns the
/// authenticated resolver, or `None` when the user skipped/never had an interactive prompt.
fn prompt_publish_auth(
    profile: &Path,
    auth: skills_hub::github_auth::GitHubAuth,
    prompt: Option<&mut PublishPrompt<'_>>,
) -> Option<skills_hub::github_auth::GitHubAuth> {
    if auth.auth_method() != "anonymous" {
        return Some(auth);
    }
    let prompt = prompt?;
    let token = prompt("GitHub token (leave blank to cancel)")?;
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    let _ = hermes_config::env_file::set_env_value(profile, "GITHUB_TOKEN", token);
    Some(auth.with_pat_token(Some(token.to_owned())))
}

/// `hermes skills publish <path> [--to github] [--repo owner/repo]` — scan locally with Skills
/// Guard, then publish through the injectable GitHub seam (or report ClawHub manual submission).
/// Interactive TTY sessions prompt for a GitHub token when the env/`gh`/App chain is anonymous;
/// non-interactive runs keep the existing error hint and never block on stdin.
pub fn publish(profile: &Path, skill_path: &str, target: &str, repo: &str) -> Result<()> {
    let interactive = crate::skills_secret_prompt::is_interactive_stdin();
    let mut prompt = |message: &str| {
        interactive
            .then(|| crate::skills_secret_prompt::prompt_secret_value(message, None))
            .flatten()
    };
    publish_with_prompt(profile, skill_path, target, repo, Some(&mut prompt))
}

/// `publish` with an injectable credential prompt seam (tests pass a scripted closure).
pub fn publish_with_prompt<F>(
    profile: &Path,
    skill_path: &str,
    target: &str,
    repo: &str,
    mut prompt: Option<&mut F>,
) -> Result<()>
where
    F: FnMut(&str) -> Option<String>,
{
    let preview = match skills_hub::publish::preview_publish(profile, skill_path) {
        Ok(preview) => preview,
        Err(error) => {
            println!("Error: {error}");
            return Ok(());
        }
    };
    println!("Scanning '{}' before publish...", preview.name);
    println!("{}", preview.report);
    if preview.scan.verdict == "dangerous" {
        println!("Cannot publish a skill with DANGEROUS verdict.\n");
        return Ok(());
    }
    if target == "clawhub" {
        println!(
            "ClawHub publishing is not yet supported. Submit manually at https://clawhub.ai/submit\n"
        );
        return Ok(());
    }
    if target != "github" {
        println!("Unknown target: {target}. Use 'github' or 'clawhub'.\n");
        return Ok(());
    }
    if repo.trim().is_empty() {
        println!(
            "Error: --repo required for GitHub publish.\nUsage: hermes skills publish <path> --to github --repo owner/repo"
        );
        return Ok(());
    }
    let settings = skills_hub::HubSettings::from_env(profile);
    let client = settings.client();
    let auth = skills_hub::github_auth::GitHubAuth::new(client.clone())
        .with_app_api_base(&settings.api_base)
        .with_pat_token(settings.github_token.clone());
    let prompt_ref: Option<&mut PublishPrompt<'_>> = prompt
        .as_mut()
        .map(|closure| closure as &mut PublishPrompt<'_>);
    let Some(auth) = prompt_publish_auth(profile, auth, prompt_ref) else {
        println!(
            "Error: GitHub authentication required.\nSet GITHUB_TOKEN in {}/.env or run 'gh auth login'.",
            profile.display()
        );
        return Ok(());
    };
    println!("Publishing '{}' to {repo}...", preview.name);
    match skills_hub::publish::publish_prepared(
        profile, &preview, target, repo, &settings, &client, &auth,
    ) {
        Ok(message) => println!("{message}\n"),
        Err(error) => println!("Error: {error}\n"),
    }
    Ok(())
}

/// `hermes skills snapshot export <output|->`.
pub fn snapshot_export(profile: &Path, output: &str) -> Result<()> {
    let snapshot = skills_hub::snapshot::export_snapshot(profile).map_err(anyhow::Error::msg)?;
    let mut payload = serde_json::to_string_pretty(&snapshot)?;
    payload.push('\n');
    if output == "-" {
        print!("{payload}");
        return Ok(());
    }
    std::fs::write(output, payload)?;
    let skills = snapshot
        .get("skills")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let taps = snapshot
        .get("taps")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    println!("Snapshot exported: {output}");
    println!("{skills} skill(s), {taps} tap(s)\n");
    Ok(())
}

/// `hermes skills snapshot import <input> [--force] [--yes]`.
pub fn snapshot_import(profile: &Path, input: &str, force: bool, skip_confirm: bool) -> Result<()> {
    let path = Path::new(input);
    if !path.exists() {
        fail(&format!("File not found: {input}"));
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => fail(&format!("Could not read {input}: {error}")),
    };
    let snapshot: Value = match serde_json::from_str(text.trim_start_matches('\u{feff}')) {
        Ok(value) => value,
        Err(_) => fail(&format!("Invalid JSON in {input}")),
    };
    let taps = skills_hub::snapshot::parse_snapshot_taps(&snapshot);
    if !taps.is_empty() {
        if let Err(error) = skills_hub::snapshot::restore_snapshot_taps(profile, &snapshot) {
            fail(&format!("Could not restore snapshot taps: {error}"));
        }
        println!("Restored {} tap(s)", taps.len());
    }
    let skills = skills_hub::snapshot::parse_snapshot_skills(&snapshot);
    if skills.is_empty() {
        println!("No skills in snapshot to install.\n");
        return Ok(());
    }
    println!("Importing {} skill(s) from snapshot...\n", skills.len());
    let mut failed: Vec<String> = Vec::new();
    for entry in skills {
        if entry.identifier.is_empty() {
            println!("Skipping entry with no identifier: {}", entry.name);
            continue;
        }
        println!("--- {} ---", entry.name);
        if let Err(error) = install_inner(
            profile,
            &entry.identifier,
            &entry.category,
            None,
            force,
            skip_confirm,
        ) {
            println!("Error: {error}");
            failed.push(entry.name);
        }
    }
    if !failed.is_empty() {
        fail(&format!(
            "Snapshot import incomplete. Not installed: {} (see the messages above).\n",
            failed.join(", ")
        ));
    }
    println!("Snapshot import complete.\n");
    Ok(())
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
        if let Some(dir) = result.get("backup_dir").and_then(Value::as_str)
            && !dir.is_empty()
        {
            println!("Backup dir: {dir}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use hermes_tools::skills_hub::github_auth::GitHubAuth;
    use hermes_tools::skills_hub::http::{HttpClient, HttpRequest, HttpResponse, HubClient};

    struct NoHttp;

    impl HttpClient for NoHttp {
        fn get(&self, _request: &HttpRequest) -> Result<HttpResponse, String> {
            Err("unused".to_owned())
        }
    }

    fn anonymous_auth() -> GitHubAuth {
        GitHubAuth::anonymous(HubClient::new(Arc::new(NoHttp)))
    }

    #[test]
    fn publish_prompt_captures_github_token_persists_and_authenticates() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let mut prompts = Vec::new();
        let mut answer = |message: &str| {
            prompts.push(message.to_owned());
            Some("  tok-from-prompt  ".to_owned())
        };
        let auth = prompt_publish_auth(profile, anonymous_auth(), Some(&mut answer))
            .expect("prompt supplies credentials");
        assert_ne!(auth.auth_method(), "anonymous");
        assert!(
            auth.headers("application/vnd.github+json")
                .get("Authorization")
                .is_some_and(|value| value.contains("tok-from-prompt")),
            "{:?}",
            auth.headers("application/vnd.github+json")
        );
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("GitHub token"), "{:?}", prompts);
        let env_text = std::fs::read_to_string(profile.join(".env")).unwrap();
        assert!(
            env_text.contains("GITHUB_TOKEN=tok-from-prompt"),
            "{env_text}"
        );
    }

    #[test]
    fn publish_prompt_blank_cancel_or_noninteractive_falls_back_to_error() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let mut blank = |_message: &str| Some("   ".to_owned());
        assert!(prompt_publish_auth(profile, anonymous_auth(), Some(&mut blank)).is_none());
        let mut eof = |_message: &str| None;
        assert!(prompt_publish_auth(profile, anonymous_auth(), Some(&mut eof)).is_none());
        assert!(prompt_publish_auth(profile, anonymous_auth(), None).is_none());
        assert!(!profile.join(".env").exists());
        // An already-authenticated resolver never prompts.
        let authenticated = anonymous_auth().with_pat_token(Some("existing".to_owned()));
        assert!(prompt_publish_auth(profile, authenticated, None).is_some());
    }
}
