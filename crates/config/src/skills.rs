//! `skills.*` configuration helpers shared by the tools and CLI.
//!
//! Mirrors the path half of upstream `agent/skill_utils.py`: `skills.create_dir` is where new
//! skills land (relative to the profile root, `~`/`$VAR` expanded), and `skills.external_dirs`
//! are additional read/write roots scanned after the profile's own `skills/` directory.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::document;
use crate::profile_config;

/// Which root a skill was discovered under. Precedence mirrors upstream: local profile skills,
/// then `skills.create_dir`, then `skills.external_dirs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkillRootKind {
    Local,
    CreateDir,
    External,
}

impl SkillRootKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::CreateDir => "create_dir",
            Self::External => "external",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRoot {
    pub kind: SkillRootKind,
    pub path: PathBuf,
}

/// The profile's parsed `config.yaml`; an absent or unparseable file yields an empty mapping.
pub fn read_skills_config(profile: &Path) -> Value {
    profile_config::read_config(profile)
        .ok()
        .and_then(|source| document::parse_document(&source).ok())
        .unwrap_or(Value::Null)
}

pub fn section(config: &Value) -> Option<&serde_json::Map<String, Value>> {
    config.get("skills")?.as_object()
}

/// A scalar-or-list config entry as stripped non-empty strings. A JSON/YAML array stored as a
/// quoted string (the shape `hermes config set` writes) is parsed as a list, never split on
/// characters; any other bare scalar is one item.
pub fn config_string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            if trimmed.starts_with('[') {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
                    return items
                        .into_iter()
                        .filter_map(|item| item.as_str().map(|text| text.trim().to_owned()))
                        .filter(|text| !text.is_empty())
                        .collect();
                }
                if let Some(Value::Array(items)) = document::parse_document(trimmed).ok() {
                    return items
                        .into_iter()
                        .filter_map(|item| item.as_str().map(|text| text.trim().to_owned()))
                        .filter(|text| !text.is_empty())
                        .collect();
                }
            }
            vec![trimmed.to_owned()]
        }
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .filter(|text| !text.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Expand `~`, `~/...` and `$VAR` / `${VAR}` (undefined variables stay literal, as Python's
/// `os.path.expandvars`).
pub fn expand_path(entry: &str) -> PathBuf {
    let mut expanded = entry.trim().to_owned();
    if expanded == "~" || expanded.starts_with("~/") || expanded.starts_with("~\\") {
        if let Some(home) = home_dir() {
            expanded = format!("{}{}", home.display(), &expanded[1..]);
        }
    }
    let mut out = String::with_capacity(expanded.len());
    let chars: Vec<char> = expanded.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let next = chars.get(index + 1).copied();
        let (name, consumed) = match next {
            Some('{') => {
                let close = chars[index + 2..].iter().position(|ch| *ch == '}');
                match close {
                    Some(offset) => {
                        let name: String = chars[index + 2..index + 2 + offset].iter().collect();
                        (name, offset + 3)
                    }
                    None => (String::new(), 0),
                }
            }
            Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {
                let mut end = index + 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                (chars[index + 1..end].iter().collect(), end - index)
            }
            _ => (String::new(), 0),
        };
        if consumed == 0 {
            out.push('$');
            index += 1;
            continue;
        }
        match std::env::var(&name) {
            Ok(value) => out.push_str(&value),
            Err(_) => {
                out.extend(chars[index..index + consumed].iter());
            }
        }
        index += consumed;
    }
    PathBuf::from(out)
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_against_profile(profile: &Path, entry: &str) -> PathBuf {
    let expanded = expand_path(entry);
    if expanded.is_absolute() {
        absolute(&expanded)
    } else {
        absolute(&profile.join(expanded))
    }
}

fn resolve_existing(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// Configured `skills.create_dir` (need not exist yet), or `None` when unset, blank, or equal to
/// the profile's own `skills/` directory.
pub fn create_dir(profile: &Path, config: &Value) -> Option<PathBuf> {
    let raw = section(config)?.get("create_dir")?;
    let entry = match raw {
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    if entry.is_empty() {
        return None;
    }
    let resolved = resolve_against_profile(profile, &entry);
    let local = resolve_existing(absolute(&profile.join("skills")));
    if resolve_existing(resolved.clone()) == local {
        return None;
    }
    Some(resolved)
}

/// Validated, deduplicated `skills.external_dirs` (existing directories only), excluding the
/// profile's own skills directory and its create_dir.
pub fn external_dirs(profile: &Path, config: &Value) -> Vec<PathBuf> {
    let Some(skills) = section(config) else {
        return Vec::new();
    };
    let local = resolve_existing(absolute(&profile.join("skills")));
    let create = create_dir(profile, config).map(resolve_existing);
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for entry in config_string_list(skills.get("external_dirs")) {
        let candidate = resolve_existing(resolve_against_profile(profile, &entry));
        if candidate == local || Some(&candidate) == create.as_ref() {
            continue;
        }
        if candidate.is_dir() && seen.insert(candidate.clone()) {
            result.push(candidate);
        }
    }
    result
}

/// Every skill search root in precedence order: local profile `skills/`, `skills.create_dir`
/// when it exists, then existing `skills.external_dirs`.
pub fn skill_roots(profile: &Path, config: &Value) -> Vec<SkillRoot> {
    let mut roots = vec![SkillRoot {
        kind: SkillRootKind::Local,
        path: absolute(&profile.join("skills")),
    }];
    if let Some(create) = create_dir(profile, config)
        && create.is_dir()
    {
        roots.push(SkillRoot {
            kind: SkillRootKind::CreateDir,
            path: resolve_existing(create),
        });
    }
    for external in external_dirs(profile, config) {
        roots.push(SkillRoot {
            kind: SkillRootKind::External,
            path: external,
        });
    }
    roots
}

/// `skills.ledger` (default true) and `skills.ledger_max_bytes` (default 5 MiB).
pub fn ledger_enabled(config: &Value) -> bool {
    section(config)
        .and_then(|skills| skills.get("ledger"))
        .map(|value| match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "false" | "0" | "no" | "off"
            ),
            Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
            _ => true,
        })
        .unwrap_or(true)
}

pub fn ledger_max_bytes(config: &Value) -> usize {
    let value = section(config).and_then(|skills| skills.get("ledger_max_bytes"));
    let parsed = match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(number) if number <= 0 => 0,
        Some(number) => usize::try_from(number).unwrap_or(0),
        None => 5 * 1024 * 1024,
    }
}

/// `curator.prune_builtins` (default false).
pub fn prune_builtins(config: &Value) -> bool {
    config
        .get("curator")
        .and_then(|curator| curator.get("prune_builtins"))
        .is_some_and(|value| match value {
            Value::Bool(flag) => *flag,
            Value::String(text) => matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            ),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_string_list_keeps_scalar_whole_and_parses_array_strings() {
        assert_eq!(config_string_list(Some(&json!("a,b"))), ["a,b"]);
        assert_eq!(
            config_string_list(Some(&json!("[\"a\", \"b\"]"))),
            ["a", "b"]
        );
        assert_eq!(
            config_string_list(Some(&json!(["x", " ", "y"]))),
            ["x", "y"]
        );
        assert!(config_string_list(Some(&json!(null))).is_empty());
    }

    #[test]
    fn create_dir_and_external_dirs_resolve_relative_and_absolute_paths() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profiles/coder");
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        let external = temp.path().join("vault");
        std::fs::create_dir_all(&external).unwrap();
        let config = json!({
            "skills": {
                "create_dir": "brain",
                "external_dirs": [external.display().to_string(), profile.join("skills").display().to_string()]
            }
        });
        let create = create_dir(&profile, &config).unwrap();
        assert_eq!(create, std::path::absolute(profile.join("brain")).unwrap());
        let dirs = external_dirs(&profile, &config);
        assert_eq!(dirs, vec![std::fs::canonicalize(&external).unwrap()]);
        // create_dir equal to the local skills dir counts as unset.
        let same = json!({"skills": {"create_dir": profile.join("skills").display().to_string()}});
        assert_eq!(create_dir(&profile, &same), None);
        assert_eq!(
            create_dir(&profile, &json!({"skills": {"create_dir": ""}})),
            None
        );
    }

    #[test]
    fn skill_roots_skip_missing_create_dir_and_order_precedence() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        let external = temp.path().join("ext");
        std::fs::create_dir_all(&external).unwrap();
        let config = json!({"skills": {
            "create_dir": temp.path().join("not-yet").display().to_string(),
            "external_dirs": [external.display().to_string()],
        }});
        let roots = skill_roots(&profile, &config);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].kind, SkillRootKind::Local);
        assert_eq!(roots[1].kind, SkillRootKind::External);
        std::fs::create_dir_all(temp.path().join("not-yet")).unwrap();
        let roots = skill_roots(&profile, &config);
        assert_eq!(roots.len(), 3);
        assert_eq!(roots[1].kind, SkillRootKind::CreateDir);
    }

    #[test]
    fn ledger_and_curator_settings_parse() {
        assert!(ledger_enabled(&json!({})));
        assert!(!ledger_enabled(&json!({"skills": {"ledger": false}})));
        assert_eq!(
            ledger_max_bytes(&json!({"skills": {"ledger_max_bytes": 0}})),
            0
        );
        assert_eq!(ledger_max_bytes(&json!({})), 5 * 1024 * 1024);
        assert!(prune_builtins(
            &json!({"curator": {"prune_builtins": true}})
        ));
        assert!(!prune_builtins(&json!({})));
    }
}
