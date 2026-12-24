//! `hermes plugins doctor` — bounded static runtime-backed plugin diagnostics.
//!
//! Resolves an explicit plugin directory, category directory or installed plugin id, runs the
//! admission validation checks plus v2 manifest/hook/dependency warnings, and reports a
//! `Plugin Doctor:` summary. Python import/registration probing (upstream's subprocess-isolated
//! harness) is not executed by this native port; that limitation is stated in the report.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use crate::plugin_scan::scan_plugin;
use crate::plugin_store::{manifest_file, parse_manifest_file};
use crate::plugin_validate::validate_dir;

const MANIFEST_NAMES: [&str; 3] = ["plugin.yaml", "plugin.yml", "plugin.json"];
const STAGING_SKIPPED_DIRS: [&str; 3] = [".git", "__pycache__", ".pytest_cache"];

fn has_manifest(path: &Path) -> bool {
    MANIFEST_NAMES
        .iter()
        .any(|name| path.join(name).exists() || path.join(name).is_symlink())
}

fn candidate_dirs(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|child| child.is_dir() && !child.is_symlink())
        .filter(|child| {
            child
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    !STAGING_SKIPPED_DIRS.contains(&name)
                        && !(name.starts_with("__") && name.ends_with("__"))
                        && !matches!(
                            name,
                            ".claude-plugin"
                                | ".codex-plugin"
                                | ".cursor-plugin"
                                | ".devin-plugin"
                                | ".kimi-plugin"
                        )
                })
        })
        .collect();
    out.sort();
    out
}

fn category_plugins(path: &Path) -> Vec<PathBuf> {
    let children = candidate_dirs(path);
    if !children.is_empty() && children.iter().all(|child| has_manifest(child)) {
        children
    } else {
        Vec::new()
    }
}

fn holds_plugin(path: &Path) -> bool {
    path.is_dir() && (has_manifest(path) || !category_plugins(path).is_empty())
}

fn is_plugin_id(raw: &str) -> bool {
    if raw.is_empty() || Path::new(raw).is_absolute() {
        return false;
    }
    Path::new(raw).components().all(|component| {
        !matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    })
}

fn expand_home(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_plugin_path(root: &Path, target: &str) -> std::result::Result<PathBuf, String> {
    let raw = if target.trim().is_empty() {
        "."
    } else {
        target
    };
    let direct = expand_home(raw);
    if direct.is_dir() && holds_plugin(&direct) {
        return fs::canonicalize(&direct).map_err(|error| error.to_string());
    }
    if is_plugin_id(raw) && direct.is_dir() && direct.join("plugin.yaml").is_file() {
        // An explicit relative directory with a manifest is a valid direct target.
    } else if is_plugin_id(raw) {
        let mut candidates = vec![root.join("plugins").join(raw)];
        candidates.push(Path::new(".hermes").join("plugins").join(raw));
        for candidate in candidates {
            if holds_plugin(&candidate) {
                return fs::canonicalize(&candidate).map_err(|error| error.to_string());
            }
        }
    }
    if direct.is_dir() {
        let nested = candidate_dirs(&direct)
            .into_iter()
            .filter(|child| has_manifest(child))
            .map(|child| {
                let name = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if raw == "." {
                    Path::new(".").join(name).to_string_lossy().into_owned()
                } else {
                    Path::new(raw).join(name).to_string_lossy().into_owned()
                }
            })
            .collect::<Vec<_>>();
        let hint = if nested.is_empty() {
            "Point Doctor at a plugin directory.".to_owned()
        } else {
            format!(
                "Point Doctor at a plugin directory inside it: {}.",
                nested.join(", ")
            )
        };
        return Err(format!(
            "{} holds no plugin manifest ({}), and {raw:?} is not an installed plugin id. {hint}",
            fs::canonicalize(&direct)
                .unwrap_or(direct.clone())
                .display(),
            MANIFEST_NAMES.join(", ")
        ));
    }
    Err(format!(
        "Plugin {raw:?} was not found as a path or installed plugin id"
    ))
}

fn manifest_kind(manifest: &Value) -> String {
    manifest
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("standalone")
        .to_owned()
}

fn check_manifest_v2(
    manifest: &Value,
    dir: &Path,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    if let Some(raw) = manifest.get("api_version").filter(|value| !value.is_null()) {
        match raw.as_i64() {
            Some(version) if version >= 1 => {}
            Some(version) => warnings.push(format!(
                "api_version {version} is not a valid API generation (>= 1)"
            )),
            None => warnings.push("api_version is not an integer".to_owned()),
        }
    }
    if let Some(deps) = manifest
        .get("python_dependencies")
        .and_then(Value::as_array)
    {
        for dep in deps.iter().filter_map(Value::as_str) {
            if !dep.contains('<') && !dep.contains("==") && !dep.contains("~=") {
                warnings.push(format!(
                    "python_dependencies entry {dep:?} has no upper bound — pin an upper bound (e.g. 'pkg>=1.0,<2') per the dependency policy"
                ));
            }
        }
    }
    let pyproject = dir.join("pyproject.toml");
    if let Ok(text) = fs::read_to_string(&pyproject) {
        let mut opened = 0i32;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && !trimmed.contains(']') {
                errors.push("Invalid pyproject.toml: unclosed table header".to_owned());
                return;
            }
            for ch in trimmed.chars() {
                match ch {
                    '[' => opened += 1,
                    ']' => opened -= 1,
                    _ => {}
                }
            }
            if opened < 0 {
                errors.push("Invalid pyproject.toml: unbalanced brackets".to_owned());
                return;
            }
        }
        if opened != 0 {
            errors.push("Invalid pyproject.toml: unbalanced brackets".to_owned());
        }
    } else if pyproject.exists() {
        errors.push("Cannot read plugin Python requirements: pyproject.toml".to_owned());
    }
}

fn check_desktop_stale_copy(root: &Path, dir: &Path, warnings: &mut Vec<String>) {
    let source_dir: PathBuf = if dir.join("desktop/plugin.js").is_file() {
        dir.join("desktop")
    } else if dir.join("plugin.js").is_file() && dir.join("dashboard").is_dir() {
        dir.to_path_buf()
    } else {
        return;
    };
    let source = source_dir.join("plugin.js");
    let Ok(source_bytes) = fs::read(&source) else {
        return;
    };
    let app_root = root.join("desktop-plugins");
    let Ok(entries) = fs::read_dir(&app_root) else {
        return;
    };
    for entry in entries.flatten() {
        let copy_dir = entry.path();
        let marker_path = copy_dir.join(".hermes-package.json");
        let Ok(marker_text) = fs::read_to_string(&marker_path) else {
            continue;
        };
        let Ok(marker) = serde_json::from_str::<Value>(&marker_text) else {
            continue;
        };
        let Some(marker_source) = marker.get("source").and_then(Value::as_str) else {
            continue;
        };
        let same = fs::canonicalize(marker_source).ok()
            == fs::canonicalize(source_dir.parent().unwrap_or(dir)).ok();
        if !same {
            continue;
        }
        if let Ok(copy_bytes) = fs::read(copy_dir.join("plugin.js"))
            && copy_bytes == source_bytes
        {
            return;
        }
        warnings.push(format!(
            "Desktop runs a stale copy of {} ({}); refresh it from the Desktop app or restart it.",
            source.strip_prefix(dir).unwrap_or(&source).display(),
            copy_dir.display()
        ));
        return;
    }
}

/// Print the doctor report for `target` and return whether it passed.
pub(crate) fn doctor(root: &Path, target: &str, ci: bool) -> Result<bool> {
    let path = match resolve_plugin_path(root, target) {
        Ok(path) => path,
        Err(message) => {
            println!("Plugin Doctor: {}", expand_home(target).display());
            println!("  ERROR: {message}");
            println!("  registrations: 0 tool(s), 0 hook(s)");
            return Ok(!ci);
        }
    };
    println!("Plugin Doctor: {}", path.display());
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let check_dir = if manifest_file(&path).is_none() {
        let members = category_plugins(&path);
        if members.len() > 1 {
            let names = members
                .iter()
                .map(|member| {
                    member
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            println!(
                "  ERROR: {} holds {} plugins ({}); point Doctor at one of them",
                path.display(),
                members.len(),
                names.join(", ")
            );
            println!("  registrations: 0 tool(s), 0 hook(s)");
            return Ok(!ci);
        }
        members.into_iter().next().unwrap_or_else(|| path.clone())
    } else {
        path.clone()
    };
    let manifest = manifest_file(&check_dir).and_then(|file| parse_manifest_file(&file).ok());
    if let Some(manifest) = &manifest {
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("(no name)");
        let version = manifest
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.trim().is_empty())
            .unwrap_or("(no version)");
        println!("  manifest: {name} {version} ({})", manifest_kind(manifest));
    }
    let report = validate_dir(&check_dir);
    for (name, ok, detail) in &report.checks {
        if !ok {
            if name == "manifest fields" {
                warnings.push(format!("{name}: {detail}"));
            } else {
                errors.push(format!("{name}: {detail}"));
            }
        }
    }
    warnings.extend(report.warnings.iter().cloned());
    if let Some(manifest) = &manifest {
        if let Some(raw) = manifest.get("manifest_version").and_then(Value::as_i64)
            && raw > crate::plugin_store::SUPPORTED_MANIFEST_VERSION
        {
            warnings.push(format!(
                "manifest_version {raw} is newer than this Hermes supports ({}); unknown fields are ignored",
                crate::plugin_store::SUPPORTED_MANIFEST_VERSION
            ));
        }
        check_manifest_v2(manifest, &check_dir, &mut errors, &mut warnings);
        for key in ["provides_tools", "provides_hooks"] {
            if let Some(value) = manifest.get(key)
                && !value.is_array()
            {
                errors.push(format!("{key} must be a list"));
            }
        }
        if let Some(tools) = manifest.get("provides_tools").and_then(Value::as_array)
            && !tools.is_empty()
        {
            warnings.push(format!(
                "manifest declares {} tool(s); static doctor does not execute plugin code to verify runtime registration",
                tools.len()
            ));
        }
        if let Some(hooks) = manifest.get("provides_hooks").and_then(Value::as_array)
            && !hooks.is_empty()
        {
            warnings.push(format!(
                "manifest declares {} hook(s); static doctor does not execute plugin code to verify runtime registration",
                hooks.len()
            ));
        }
    }
    let scan = scan_plugin(&check_dir);
    if scan.is_dangerous() {
        errors.push(format!(
            "security scan: dangerous verdict ({})",
            scan.findings.len()
        ));
    } else if scan.verdict == "caution" {
        warnings.push(format!(
            "security scan caution: {} finding(s)",
            scan.findings.len()
        ));
    }
    check_desktop_stale_copy(root, &check_dir, &mut warnings);
    for warning in &warnings {
        println!("  WARN: {warning}");
    }
    for error in &errors {
        println!("  ERROR: {error}");
    }
    let ok = errors.is_empty();
    if ok {
        println!("  OK: static runtime discovery, manifest parsing and validation passed");
    }
    println!("  registrations: 0 tool(s), 0 hook(s)");
    println!("  note: Python import/registration probe is not ported; validated statically");
    Ok(ok || !ci)
}
