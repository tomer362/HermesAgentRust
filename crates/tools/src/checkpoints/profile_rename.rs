//! Rekey profile-local checkpoint projects after a named profile directory moves
//! (`agent/checkpoints/manager_profile_rename.py`).
//!
//! The store moves with the profile, but project identity (ref, metadata, agent-write ledger)
//! is a hash of the absolute workdir. Workdirs beneath the old profile directory receive a new
//! hash after the rename; this module installs them under the new identity and drops the old
//! one, preserving history taken under either name across retries.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};

use super::git;
use super::manager::{PROJECTS_DIRNAME, STORE_DIRNAME, normalize_path, project_hash, ref_name};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MigrationReport {
    pub scanned: usize,
    pub migrated: usize,
    pub errors: usize,
}

fn git_bin() -> String {
    std::env::var("HERMES_CHECKPOINT_GIT").unwrap_or_else(|_| "git".to_owned())
}

fn run_git(store: &Path, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> git::GitOutput {
    git::run(
        &git_bin(),
        args,
        store,
        Some(cwd),
        None,
        extra_env,
        Duration::from_secs(30),
    )
}

fn strip_bom(text: &str) -> &str {
    text.trim_start_matches('\u{feff}')
}

fn read_projects(store: &Path) -> Vec<(String, Value)> {
    let Ok(entries) = fs::read_dir(store.join(PROJECTS_DIRNAME)) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(strip_bom(&text)) else {
            continue;
        };
        if !meta.is_object() {
            continue;
        }
        let hash = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        rows.push((hash, meta));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows
}

fn ref_tip(store: &Path, cwd: &Path, reference: &str) -> Option<String> {
    let output = run_git(
        store,
        cwd,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        &[],
    );
    output
        .success
        .then(|| output.text())
        .filter(|tip| !tip.is_empty())
}

fn meta_path(store: &Path, hash: &str) -> std::path::PathBuf {
    store.join(PROJECTS_DIRNAME).join(format!("{hash}.json"))
}

fn ledger_path(store: &Path, hash: &str) -> std::path::PathBuf {
    store.join("ledgers").join(format!("{hash}.json"))
}

fn index_path(store: &Path, hash: &str) -> std::path::PathBuf {
    store.join("indexes").join(hash)
}

fn load_ledger(store: &Path, hash: &str) -> HashMap<String, Value> {
    let Ok(text) = fs::read_to_string(ledger_path(store, hash)) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(strip_bom(&text)) else {
        return HashMap::new();
    };
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn save_ledger(store: &Path, hash: &str, ledger: &HashMap<String, Value>) {
    let path = ledger_path(store, hash);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, json!(ledger).to_string());
}

fn rebase_ledger_paths(
    ledger: HashMap<String, Value>,
    old_workdir: &Path,
    new_workdir: &Path,
) -> HashMap<String, Value> {
    ledger
        .into_iter()
        .map(|(raw_path, entry)| {
            if let Ok(relative) = Path::new(&raw_path).strip_prefix(old_workdir) {
                (
                    new_workdir.join(relative).to_string_lossy().into_owned(),
                    entry,
                )
            } else {
                (raw_path, entry)
            }
        })
        .collect()
}

fn volume_evidence(workdir: &Path) -> Value {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(metadata) = workdir
            .parent()
            .and_then(|parent| fs::metadata(parent).ok())
        {
            let dev = metadata.dev();
            let ino = metadata.ino();
            if dev != 0 && ino != 0 {
                return json!({"workdir_parent_dev": dev, "workdir_parent_ino": ino});
            }
        }
    }
    let _ = workdir;
    json!({})
}

fn rekey_project(
    store: &Path,
    old_hash: &str,
    meta: &Value,
    old_workdir: &Path,
    new_workdir: &Path,
) -> Result<(), String> {
    let new_hash = project_hash(new_workdir);
    let old_ref = ref_name(old_hash);
    let new_ref = ref_name(&new_hash);
    let old_tip = ref_tip(store, new_workdir, &old_ref);
    let new_tip = ref_tip(store, new_workdir, &new_ref);
    if let (Some(old_tip), Some(new_tip)) = (&old_tip, &new_tip) {
        let ancestor = run_git(
            store,
            new_workdir,
            &["merge-base", "--is-ancestor", old_tip, new_tip],
            &[],
        );
        if !ancestor.success {
            return Err(format!(
                "target identity already exists: {new_ref} does not descend from {old_ref}"
            ));
        }
    }
    let new_meta_path = meta_path(store, &new_hash);
    if !new_meta_path.exists() {
        let mut new_meta = meta.as_object().cloned().unwrap_or_default();
        new_meta.remove("_hash");
        new_meta.insert(
            "workdir".into(),
            json!(new_workdir.to_string_lossy().to_string()),
        );
        if let Some(evidence) = volume_evidence(new_workdir).as_object() {
            for (key, value) in evidence {
                new_meta.insert(key.clone(), value.clone());
            }
        }
        if let Some(parent) = new_meta_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&new_meta_path, Value::Object(new_meta).to_string())
            .map_err(|error| format!("could not write {}: {error}", new_meta_path.display()))?;
    }
    let old_ledger_path = ledger_path(store, old_hash);
    if old_ledger_path.exists() {
        let rebased = rebase_ledger_paths(load_ledger(store, old_hash), old_workdir, new_workdir);
        let mut merged = rebased;
        for (key, value) in load_ledger(store, &new_hash) {
            merged.insert(key, value); // writes under the new name are newer
        }
        save_ledger(store, &new_hash, &merged);
    }
    if let Some(old_tip) = &old_tip {
        if new_tip.is_none() {
            let created = run_git(store, new_workdir, &["update-ref", &new_ref, old_tip], &[]);
            if !created.success {
                return Err(format!("could not create {new_ref}: {}", created.stderr));
            }
        }
        let deleted = run_git(store, new_workdir, &["update-ref", "-d", &old_ref], &[]);
        if !deleted.success {
            return Err(format!("could not delete {old_ref}"));
        }
    }
    // Move per-session metadata refs to the new project identity (new identity wins).
    let old_meta_prefix = format!("refs/hermes-meta/{old_hash}");
    let refs = run_git(
        store,
        new_workdir,
        &["for-each-ref", "--format=%(refname)", &old_meta_prefix],
        &[],
    );
    if refs.success {
        for old_meta_ref in refs
            .text()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            let Some(suffix) = old_meta_ref.strip_prefix(&format!("{old_meta_prefix}/")) else {
                continue;
            };
            let new_meta_ref = format!("refs/hermes-meta/{new_hash}/{suffix}");
            if ref_tip(store, new_workdir, &new_meta_ref).is_none() {
                let sha = run_git(
                    store,
                    new_workdir,
                    &[
                        "rev-parse",
                        "--verify",
                        &format!("{old_meta_ref}^{{commit}}"),
                    ],
                    &[],
                );
                if sha.success {
                    let tip = sha.text();
                    if !tip.is_empty() {
                        let _ = run_git(
                            store,
                            new_workdir,
                            &["update-ref", &new_meta_ref, &tip],
                            &[],
                        );
                    }
                }
            }
            let _ = run_git(store, new_workdir, &["update-ref", "-d", old_meta_ref], &[]);
        }
    }
    let _ = fs::remove_file(meta_path(store, old_hash));
    let _ = fs::remove_file(&old_ledger_path);
    let _ = fs::remove_file(index_path(store, old_hash));
    Ok(())
}

/// Rekey checkpoint projects whose workdirs moved with a profile rename. Only workdirs
/// beneath `old_profile_dir` are affected; external workdirs keep their absolute path/hash.
pub fn migrate_profile_checkpoint_projects(
    old_profile_dir: &Path,
    new_profile_dir: &Path,
) -> MigrationReport {
    let old_root = normalize_path(old_profile_dir);
    let new_root = normalize_path(new_profile_dir);
    let store = new_root.join("checkpoints").join(STORE_DIRNAME);
    let mut report = MigrationReport::default();
    if !store.join("HEAD").exists() {
        return report;
    }
    let probe = git::run(
        &git_bin(),
        &["--version"],
        &store,
        None,
        None,
        &[],
        Duration::from_secs(30),
    );
    if !probe.success {
        report.errors = 1;
        return report;
    }
    for (hash, meta) in read_projects(&store) {
        report.scanned += 1;
        let raw_workdir = meta.get("workdir").and_then(Value::as_str).unwrap_or("");
        if raw_workdir.is_empty() {
            continue;
        }
        let old_workdir = normalize_path(Path::new(raw_workdir));
        let Ok(relative) = old_workdir.strip_prefix(&old_root) else {
            continue;
        };
        let new_workdir = new_root.join(relative);
        if !new_workdir.is_dir() {
            continue;
        }
        match rekey_project(&store, &hash, &meta, &old_workdir, &new_workdir) {
            Ok(()) => report.migrated += 1,
            Err(_) => report.errors += 1,
        }
    }
    report
}
