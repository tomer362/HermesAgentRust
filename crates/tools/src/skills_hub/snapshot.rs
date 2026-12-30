//! Skills Hub snapshot export/import data helpers (`hermes_cli/skills_hub.py::{do_snapshot_export,
//! do_snapshot_import}`): installed hub skills + custom taps as a portable JSON document.

use std::path::Path;

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::skills_admin;

/// Snapshot rows for installed hub skills, sorted by name, with category derived from the
/// install path parent when nested.
pub fn export_snapshot(profile: &Path) -> Result<Value, String> {
    let installed = super::list_installed(profile);
    let skills: Vec<Value> = installed
        .into_iter()
        .map(|entry| {
            let install_path = entry
                .get("install_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let category = install_path
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_owned())
                .unwrap_or_default();
            json!({
                "name": entry.get("name").cloned().unwrap_or(Value::Null),
                "source": entry.get("source").cloned().unwrap_or(json!("")),
                "identifier": entry.get("identifier").cloned().unwrap_or(json!("")),
                "category": category,
            })
        })
        .collect();
    let taps: Vec<Value> = skills_admin::list_taps(profile)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|tap| json!({"repo": tap.repo, "path": tap.path}))
        .collect();
    Ok(json!({
        "hermes_version": "0.1.0",
        "exported_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "skills": skills,
        "taps": taps,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSkill {
    pub name: String,
    pub source: String,
    pub identifier: String,
    pub category: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotTap {
    pub repo: String,
    pub path: String,
}

/// Parse the `skills` list from a snapshot document; malformed entries are skipped, entries
/// without an identifier are returned with an empty identifier so the caller can report them.
pub fn parse_snapshot_skills(snapshot: &Value) -> Vec<SnapshotSkill> {
    let Some(items) = snapshot.get("skills").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .map(|entry| {
            let identifier = entry
                .get("identifier")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| identifier.clone());
            SnapshotSkill {
                name,
                source: entry
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                identifier,
                category: entry
                    .get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            }
        })
        .collect()
}

pub fn parse_snapshot_taps(snapshot: &Value) -> Vec<SnapshotTap> {
    let Some(items) = snapshot.get("taps").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_object)
        .filter_map(|entry| {
            let repo = entry
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|repo| !repo.is_empty())?
                .to_owned();
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .unwrap_or("skills/")
                .to_owned();
            Some(SnapshotTap { repo, path })
        })
        .collect()
}

/// Restore taps from a snapshot, returning how many were newly added (already-configured taps
/// are left untouched).
pub fn restore_snapshot_taps(profile: &Path, snapshot: &Value) -> Result<usize, String> {
    let mut added = 0usize;
    for tap in parse_snapshot_taps(snapshot) {
        match skills_admin::add_tap(profile, &tap.repo, Some(&tap.path)) {
            Ok(true) => added += 1,
            Ok(false) => {}
            Err(error) => return Err(format!("tap '{}': {error}", tap.repo)),
        }
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills_hub::record_install;

    #[test]
    fn export_snapshot_includes_installed_skills_and_taps() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        record_install(
            profile,
            "demo",
            "github",
            "owner/repo/demo",
            "community",
            "safe",
            "sha256:abc",
            "category/demo",
            &["SKILL.md".to_owned()],
            Some(json!({"source_url": "https://example.test"})),
        )
        .unwrap();
        skills_admin::add_tap(profile, "acme/skills", None).unwrap();
        let snapshot = export_snapshot(profile).unwrap();
        assert_eq!(snapshot["hermes_version"], "0.1.0");
        assert_eq!(snapshot["skills"][0]["name"], "demo");
        assert_eq!(snapshot["skills"][0]["identifier"], "owner/repo/demo");
        assert_eq!(snapshot["skills"][0]["category"], "category");
        assert_eq!(snapshot["taps"][0]["repo"], "acme/skills");
        assert_eq!(snapshot["taps"][0]["path"], "skills/");
        let parsed = parse_snapshot_skills(&snapshot);
        assert_eq!(
            parsed,
            vec![SnapshotSkill {
                name: "demo".into(),
                source: "github".into(),
                identifier: "owner/repo/demo".into(),
                category: "category".into(),
            }]
        );
        assert_eq!(
            parse_snapshot_taps(&snapshot),
            vec![SnapshotTap {
                repo: "acme/skills".into(),
                path: "skills/".into()
            }]
        );
    }

    #[test]
    fn restore_taps_is_idempotent_and_skips_malformed_entries() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let snapshot = json!({
            "skills": [
                {"name": "no-id"},
                {"name": "has-id", "identifier": "owner/repo/skill", "category": "ops"},
            ],
            "taps": [
                {"repo": "acme/skills", "path": "custom/"},
                {"repo": ""},
                {"path": "skills/"}
            ]
        });
        assert_eq!(restore_snapshot_taps(profile, &snapshot).unwrap(), 1);
        assert_eq!(restore_snapshot_taps(profile, &snapshot).unwrap(), 0);
        let taps = skills_admin::list_taps(profile).unwrap();
        assert_eq!(taps.len(), 1);
        assert_eq!(taps[0].repo, "acme/skills");
        assert_eq!(taps[0].path, "custom/");
        let skills = parse_snapshot_skills(&snapshot);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].identifier, "");
        assert_eq!(skills[1].identifier, "owner/repo/skill");
        assert_eq!(skills[1].category, "ops");
    }
}
