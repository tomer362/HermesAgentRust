//! `hermes import-agent --sync`: re-import registered Claude Code / Codex CLI / Cursor sources
//! whose files changed since the last import (`import-sync.json`, written by every successful
//! import of those sources).
//!
//! Sync is prompt-free and cheap: a source whose digest matches the manifest is skipped; changed
//! sources are previewed and merged/applied without confirmation. `--dry-run` previews what a
//! sync would change without touching disk.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use serde_json::Value;

use crate::migrate_agent::{
    AgentImportArgs, IMPORT_SOURCES, apply_plan_sync, plan_for, print_preview,
};

/// Skills previously imported for an agent, mapped to the destination digest recorded at import
/// time (`None` = a pre-digest manifest listed the skill as trusted). Supports the Rust
/// `imported_skills` list + `skill_digests` map, the newer upstream `imported_skills` object
/// shape, and legacy manifests that only carry an `imported_skills` list.
pub(crate) fn managed_skills(
    record: &serde_json::Map<String, Value>,
) -> BTreeMap<String, Option<String>> {
    let mut managed = BTreeMap::new();
    match record.get("imported_skills") {
        Some(Value::Object(map)) => {
            for (name, value) in map {
                managed.insert(name.clone(), value.as_str().map(str::to_owned));
            }
        }
        Some(Value::Array(items)) => {
            for name in items.iter().filter_map(Value::as_str) {
                managed.insert(name.to_owned(), None);
            }
        }
        _ => {}
    }
    if let Some(map) = record.get("skill_digests").and_then(Value::as_object) {
        for (name, value) in map {
            if let Some(digest) = value.as_str() {
                managed.insert(name.clone(), Some(digest.to_owned()));
            } else {
                managed.entry(name.clone()).or_insert(None);
            }
        }
    }
    managed
}

/// Re-import every registered source whose digest changed. `filter` restricts sync to one agent
/// name when provided; `overwrite` forces conflict replacement regardless of the stored setting.
pub(crate) fn run_sync(
    root: &Path,
    filter: Option<&str>,
    dry_run: bool,
    overwrite: bool,
) -> Result<i32> {
    let manifest_path = root.join("import-sync.json");
    let manifest = fs::read_to_string(&manifest_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let agents = manifest
        .as_ref()
        .and_then(|value| value.get("agents"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if agents.is_empty() {
        println!("No registered agent sync sources. Run `hermes import-agent <agent>` first.");
        return Ok(0);
    }
    let mut keys: Vec<String> = agents.keys().cloned().collect();
    keys.sort();
    let mut matched = false;
    let mut updated = 0usize;
    let mut failures = 0usize;
    for agent_name in keys {
        if let Some(filter) = filter
            && !agent_name.eq_ignore_ascii_case(filter.trim())
        {
            continue;
        }
        matched = true;
        let Some(source) = IMPORT_SOURCES
            .iter()
            .find(|source| source.name == agent_name)
        else {
            println!("  \u{26a0} Skipping unknown sync source '{agent_name}'");
            continue;
        };
        let Some(record) = agents.get(&agent_name).and_then(Value::as_object) else {
            println!(
                "  \u{26a0} {} sync entry is malformed; skipped",
                source.label
            );
            failures += 1;
            continue;
        };
        let Some(source_path) = record
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
        else {
            println!(
                "  \u{26a0} {} sync entry has no recorded source; skipped",
                source.label
            );
            failures += 1;
            continue;
        };
        let recorded_digest = record
            .get("digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let recorded_overwrite = record
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let previous_skill_digests = managed_skills(record);
        let args = AgentImportArgs {
            source: Some(source_path.to_owned()),
            dry_run,
            overwrite: overwrite || recorded_overwrite,
            yes: true,
            migrate_secrets: false,
            activate_routines: false,
            bots: Vec::new(),
            no_backup: true,
        };
        match plan_for(root, source.name, &args) {
            Ok(plan) => {
                let digest = plan.digest().map(str::to_owned);
                if digest.is_some() && digest == recorded_digest {
                    println!("{} is up to date.", source.label);
                    continue;
                }
                print_preview(&plan);
                if dry_run {
                    println!(
                        "Sync would update {} (dry run \u{2014} no changes written).",
                        source.label
                    );
                } else {
                    apply_plan_sync(root, &plan, args.overwrite, &previous_skill_digests)?;
                    println!("Synced {}.", source.label);
                }
                updated += 1;
            }
            Err(error) => {
                println!("  \u{26a0} {} sync failed: {error}", source.label);
                failures += 1;
            }
        }
    }
    if !matched {
        match filter {
            Some(name) => println!("No registered agent sync source named '{name}'."),
            None => println!("No registered agent sync sources."),
        }
        return Ok(0);
    }
    if updated == 0 && failures == 0 {
        println!("No agent sources changed.");
    }
    Ok(if failures > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_skills_reads_list_legacy_manifest_as_trusted() {
        let record = json!({
            "source": "/tmp/.claude",
            "digest": "abc",
            "imported_skills": ["demo", "notes"],
        });
        let managed = managed_skills(record.as_object().unwrap());
        assert_eq!(
            managed,
            BTreeMap::from([("demo".to_owned(), None), ("notes".to_owned(), None),])
        );
    }

    #[test]
    fn managed_skills_prefers_recorded_skill_digests_and_object_shape() {
        let record = json!({
            "imported_skills": {"demo": "digest-a", "old": null},
            "skill_digests": {"demo": "digest-b"},
        });
        let managed = managed_skills(record.as_object().unwrap());
        assert_eq!(
            managed,
            BTreeMap::from([
                ("demo".to_owned(), Some("digest-b".to_owned())),
                ("old".to_owned(), None),
            ])
        );
    }
}
