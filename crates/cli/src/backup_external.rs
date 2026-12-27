//! Memory-provider state stored outside the profile home, archived under `_external/`.
//!
//! Upstream asks the active `MemoryProvider.backup_paths()` for these paths; the Rust port does not
//! execute Python provider plugins, so it reads the same declarations from the provider's plugin
//! manifest, the profile's `memory.<provider>` config block and the conventional `~/.<provider>`
//! directory. Paths outside the user's home are reported and skipped (not portable).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::backup_cmd::{
    EXCLUDED_CACHE_DIRS, EXCLUDED_DIRS, EXCLUDED_NAMES, EXCLUDED_SUFFIXES, file_mode,
};
use hermes_config::memory_provider::{MemoryProviderConfig, find_installed_provider};

/// One external file to add to a full backup.
pub(crate) struct ExternalEntry {
    pub path: PathBuf,
    pub arcname: String,
    pub mode: Option<u32>,
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|home| !home.as_os_str().is_empty())
}

fn expand_tilde(raw: &str, home: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return Some(home.to_path_buf());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return Some(home.join(rest));
    }
    let path = PathBuf::from(trimmed);
    path.is_absolute().then_some(path)
}

fn collect_paths_from_value(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 5 || out.len() >= 64 {
        return;
    }
    let Value::Object(map) = value else {
        return;
    };
    if let Some(declared) = map.get("backup_paths") {
        push_declared_paths(declared, out);
    }
    for (key, child) in map {
        if key != "backup_paths" && child.is_object() {
            collect_paths_from_value(child, out, depth + 1);
        }
    }
}

fn push_declared_paths(value: &Value, out: &mut Vec<String>) {
    if out.len() >= 64 {
        return;
    }
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    out.push(text.to_owned());
                } else if item.is_array() {
                    push_declared_paths(item, out);
                }
            }
        }
        _ => {}
    }
}

fn provider_values_with_keys(values: &serde_json::Map<String, Value>, out: &mut Vec<String>) {
    for (key, value) in values {
        if key == "backup_paths" {
            push_declared_paths(value, out);
            continue;
        }
        let path_like = key == "path"
            || key == "dir"
            || key == "directory"
            || key.ends_with("_path")
            || key.ends_with("_dir")
            || matches!(
                key.as_str(),
                "data_dir" | "storage_dir" | "config_path" | "file_path" | "store_path"
            );
        if path_like && let Some(text) = value.as_str() {
            out.push(text.to_owned());
        }
    }
}

/// Existing paths declared by the active memory provider for external backup.
pub(crate) fn collect_external_paths(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(root.join("config.yaml")) else {
        return Vec::new();
    };
    let config = MemoryProviderConfig::parse(&text);
    let Some(provider) = config.provider.as_deref() else {
        return Vec::new();
    };
    let Some(home) = user_home() else {
        return Vec::new();
    };
    let mut declared = Vec::new();
    if let Some(installed) = find_installed_provider(root, provider)
        && let Some(manifest) = installed.manifest.as_ref()
    {
        collect_paths_from_value(manifest, &mut declared, 0);
    }
    let values = config.provider_values(provider);
    provider_values_with_keys(&values, &mut declared);
    declared.push(format!("~/.{provider}"));
    let root_canonical = fs::canonicalize(root).ok();
    let mut dedup: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for raw in declared {
        let Some(path) = expand_tilde(&raw, &home) else {
            continue;
        };
        let Ok(resolved) = fs::canonicalize(&path) else {
            continue;
        };
        if !resolved.exists() {
            continue;
        }
        if root_canonical
            .as_ref()
            .is_some_and(|root| resolved.starts_with(root))
        {
            continue;
        }
        dedup.entry(resolved).or_insert(path);
    }
    dedup.into_values().collect()
}

fn excluded_external(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
        .collect();
    if parts.iter().any(|part| {
        EXCLUDED_DIRS.contains(&part.as_str()) || EXCLUDED_CACHE_DIRS.contains(&part.as_str())
    }) {
        return true;
    }
    let name = parts.last().map(String::as_str).unwrap_or_default();
    EXCLUDED_NAMES.contains(&name)
        || EXCLUDED_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

fn collect_base_files(base: &Path, files: &mut Vec<PathBuf>) {
    let Ok(metadata) = fs::symlink_metadata(base) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if metadata.is_file() {
        if !excluded_external(Path::new(base.file_name().unwrap_or_default())) {
            files.push(base.to_path_buf());
        }
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    let mut stack = vec![base.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        children.sort();
        for child in children.into_iter().rev() {
            let Ok(metadata) = fs::symlink_metadata(&child) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            let relative = child.strip_prefix(base).unwrap_or(&child);
            if metadata.is_dir() {
                if !excluded_external(relative) {
                    stack.push(child);
                }
            } else if metadata.file_type().is_file() && !excluded_external(relative) {
                files.push(child);
            }
        }
    }
}

/// Collect external files to archive plus the declared bases rejected as outside home.
pub(crate) fn collect_external_entries(
    root: &Path,
) -> anyhow::Result<(Vec<ExternalEntry>, Vec<String>)> {
    let Some(home) = user_home() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let Ok(home_canonical) = fs::canonicalize(&home) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let root_canonical = fs::canonicalize(root).ok();
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for base in collect_external_paths(root) {
        let Ok(resolved) = fs::canonicalize(&base) else {
            continue;
        };
        if root_canonical
            .as_ref()
            .is_some_and(|root| resolved.starts_with(root))
        {
            continue;
        }
        if !resolved.starts_with(&home_canonical) {
            skipped.push(base.display().to_string());
            continue;
        }
        let mut files = Vec::new();
        collect_base_files(&resolved, &mut files);
        for file in files {
            let Ok(file_resolved) = fs::canonicalize(&file) else {
                continue;
            };
            let Ok(relative) = file_resolved.strip_prefix(&home_canonical) else {
                skipped.push(file.display().to_string());
                continue;
            };
            let parts: Vec<String> = relative
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(str::to_owned))
                .collect();
            if parts.is_empty() {
                continue;
            }
            let mode = fs::symlink_metadata(&file_resolved)
                .ok()
                .and_then(|metadata| file_mode(&metadata));
            entries.push(ExternalEntry {
                path: file_resolved,
                arcname: format!("_external/{}", parts.join("/")),
                mode,
            });
        }
    }
    Ok((entries, skipped))
}
