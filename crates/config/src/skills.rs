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
    Project,
    Local,
    CreateDir,
    External,
}

impl SkillRootKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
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

/// Bundled-skill source directory: `HERMES_BUNDLED_SKILLS` when it names a directory, else the
/// checkout's `skills/` directory relative to the current working directory.
pub fn bundled_skills_dir() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_BUNDLED_SKILLS") {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let fallback = PathBuf::from("skills");
    fallback.is_dir().then_some(fallback)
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
                if let Ok(Value::Array(items)) = document::parse_document(trimmed) {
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
    if (expanded == "~" || expanded.starts_with("~/") || expanded.starts_with("~\\"))
        && let Some(home) = home_dir()
    {
        expanded = format!("{}{}", home.display(), &expanded[1..]);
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

/// `skills.project_discovery` (default true): whether trusted project-local skill roots are
/// discovered for the current working directory.
pub fn project_discovery(config: &Value) -> bool {
    section(config)
        .and_then(|skills| skills.get("project_discovery"))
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

/// Resolved `skills.trusted_project_dirs` roots.
pub fn trusted_project_dirs(profile: &Path, config: &Value) -> Vec<PathBuf> {
    let Some(skills) = section(config) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for entry in config_string_list(skills.get("trusted_project_dirs")) {
        let resolved = resolve_existing(resolve_against_profile(profile, &entry));
        if seen.insert(resolved.clone()) {
            result.push(resolved);
        }
    }
    result
}

/// Nearest ancestor of `start` containing `.git` (directory or worktree file). The home directory
/// itself never counts as a project (a dotfiles checkout at home would scope every session).
pub fn find_project_root_from(start: &Path) -> Option<PathBuf> {
    let mut current = resolve_existing(absolute(start));
    let home = home_dir().map(|home| resolve_existing(absolute(&home)));
    for _ in 0..64 {
        if current.join(".git").exists() {
            return (home.as_deref() != Some(current.as_path())).then_some(current);
        }
        if !current.pop() {
            return None;
        }
    }
    None
}

/// Project root for the surface's effective working directory: `TERMINAL_CWD` when configured
/// (non-interactive workdir inheritance), else the process cwd.
pub fn find_project_root() -> Option<PathBuf> {
    let start = std::env::var_os("TERMINAL_CWD")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    find_project_root_from(&start)
}

pub fn is_project_root_trusted(profile: &Path, config: &Value, root: &Path) -> bool {
    let root = resolve_existing(root.to_path_buf());
    trusted_project_dirs(profile, config)
        .iter()
        .any(|trusted| resolve_existing(trusted.clone()) == root)
}

fn effective_project_start(start: Option<&Path>) -> Option<PathBuf> {
    match start {
        Some(path) => Some(path.to_path_buf()),
        None => std::env::var_os("TERMINAL_CWD")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok()),
    }
}

/// Project root for an explicit working directory (or the ambient `TERMINAL_CWD`/process cwd).
pub fn find_project_root_in(start: Option<&Path>) -> Option<PathBuf> {
    let start = effective_project_start(start)?;
    find_project_root_from(&start)
}

/// Trusted project-local skill directories under the project containing `start`
/// (`<root>/.hermes/skills` and `<root>/.agents/skills`), excluding the profile's own skills dir.
pub fn project_skill_dirs_for(
    profile: &Path,
    config: &Value,
    start: Option<&Path>,
) -> Vec<PathBuf> {
    if !project_discovery(config) {
        return Vec::new();
    }
    let Some(root) = find_project_root_in(start) else {
        return Vec::new();
    };
    if !is_project_root_trusted(profile, config, &root) {
        return Vec::new();
    }
    let local = resolve_existing(absolute(&profile.join("skills")));
    let mut dirs = Vec::new();
    for sub in [".hermes/skills", ".agents/skills"] {
        let candidate = root.join(sub);
        if candidate.is_dir() {
            let resolved = resolve_existing(candidate);
            if resolved != local && !dirs.contains(&resolved) {
                dirs.push(resolved);
            }
        }
    }
    dirs
}

/// Trusted project-local skill directories for the current working directory.
pub fn project_skill_dirs(profile: &Path, config: &Value) -> Vec<PathBuf> {
    project_skill_dirs_for(profile, config, None)
}

fn count_skill_mds(dir: &Path, count: &mut usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            count_skill_mds(&path, count);
        } else if entry.file_name() == "SKILL.md" {
            *count += 1;
        }
    }
}

/// `(root, skill_count)` when the project containing `cwd` (or the ambient cwd) ships
/// repo-local skills but is not trusted.
pub fn untrusted_project_skills_root_for(
    profile: &Path,
    config: &Value,
    cwd: Option<&Path>,
) -> Option<(PathBuf, usize)> {
    if !project_discovery(config) {
        return None;
    }
    let root = find_project_root_in(cwd)?;
    if is_project_root_trusted(profile, config, &root) {
        return None;
    }
    let mut count = 0;
    for sub in [".hermes/skills", ".agents/skills"] {
        let dir = root.join(sub);
        if dir.is_dir() {
            count_skill_mds(&dir, &mut count);
        }
    }
    (count > 0).then_some((root, count))
}

/// `(root, skill_count)` when the current project ships repo-local skills but is not trusted.
pub fn untrusted_project_skills_root(profile: &Path, config: &Value) -> Option<(PathBuf, usize)> {
    untrusted_project_skills_root_for(profile, config, None)
}

/// Upstream CLI banner / slash-command notice: trusted project skills loaded count, else the
/// untrusted-project notice when repo-local skills are present but not trusted.
pub fn project_skills_notice_for(
    profile: &Path,
    config: &Value,
    cwd: Option<&Path>,
) -> Option<String> {
    let dirs = project_skill_dirs_for(profile, config, cwd);
    let mut loaded = 0;
    for dir in &dirs {
        count_skill_mds(dir, &mut loaded);
    }
    if loaded > 0 {
        return Some(format!("◆ {loaded} project skill(s) loaded from this repo"));
    }
    let (root, count) = untrusted_project_skills_root_for(profile, config, cwd)?;
    Some(format!(
        "◆ {count} project skill(s) found in {} but not loaded — run `hermes skills trust` to enable them.",
        root.display()
    ))
}

/// Convenience wrapper using the ambient project working directory.
pub fn project_skills_notice(profile: &Path, config: &Value) -> Option<String> {
    project_skills_notice_for(profile, config, None)
}

/// Read the profile's skills config and compute the banner/slash notice for `cwd`.
pub fn project_skills_notice_for_profile(profile: &Path, cwd: Option<&Path>) -> Option<String> {
    let config = read_skills_config(profile);
    project_skills_notice_for(profile, &config, cwd)
}

/// Every skill search root in precedence order: trusted project-local roots, local profile
/// `skills/`, `skills.create_dir` when it exists, then existing `skills.external_dirs`.
pub fn skill_roots(profile: &Path, config: &Value) -> Vec<SkillRoot> {
    skill_roots_for(profile, config, None)
}

/// `skill_roots` with an explicit project working directory (deterministic tests / scoped
/// surfaces).
pub fn skill_roots_for(
    profile: &Path,
    config: &Value,
    project_cwd: Option<&Path>,
) -> Vec<SkillRoot> {
    let mut roots: Vec<SkillRoot> = project_skill_dirs_for(profile, config, project_cwd)
        .into_iter()
        .map(|path| SkillRoot {
            kind: SkillRootKind::Project,
            path,
        })
        .collect();
    roots.push(SkillRoot {
        kind: SkillRootKind::Local,
        path: absolute(&profile.join("skills")),
    });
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

    #[test]
    fn project_root_discovery_trust_gate_and_layout() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        let root = find_project_root_from(&nested).unwrap();
        assert_eq!(root, resolve_existing(repo.clone()));
        assert!(find_project_root_from(&temp.path().join("outside")).is_none());
        for sub in [".hermes/skills/one", ".agents/skills/two"] {
            let dir = repo.join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                "---\nname: demo\ndescription: repo\n---\nbody\n",
            )
            .unwrap();
        }
        let config = json!({"skills": {"trusted_project_dirs": [repo.display().to_string()]}});
        assert!(is_project_root_trusted(&profile, &config, &repo));
        let dirs = project_skill_dirs_for(&profile, &config, Some(&nested));
        assert_eq!(dirs.len(), 2);
        assert!(dirs[0].ends_with(".hermes/skills"));
        assert!(dirs[1].ends_with(".agents/skills"));
        let roots = skill_roots_for(&profile, &config, Some(&nested));
        let project: Vec<_> = roots
            .iter()
            .filter(|root| root.kind == SkillRootKind::Project)
            .collect();
        assert_eq!(project.len(), 2);
        // Untrusted project exposes no dirs and reports the notice count.
        let untrusted = json!({"skills": {}});
        assert!(project_skill_dirs_for(&profile, &untrusted, Some(&nested)).is_empty());
        // Discovery toggle disables both loading and the notice.
        let disabled = json!({"skills": {
            "project_discovery": false,
            "trusted_project_dirs": [repo.display().to_string()],
        }});
        assert!(project_skill_dirs_for(&profile, &disabled, Some(&nested)).is_empty());
        assert!(!project_discovery(&disabled));
        assert!(project_discovery(&json!({})));
        // Git worktree marker file counts too.
        let worktree = temp.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(
            find_project_root_from(&worktree).unwrap(),
            resolve_existing(worktree)
        );
    }

    #[test]
    fn project_skill_notices_use_explicit_cwd_and_trust_state() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(profile.join("skills")).unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let nested = repo.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        let skill = repo.join(".hermes/skills/demo");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "# Demo\n").unwrap();
        let untrusted = json!({"skills": {}});
        assert_eq!(
            untrusted_project_skills_root_for(&profile, &untrusted, Some(&nested)),
            Some((resolve_existing(repo.clone()), 1))
        );
        let notice = project_skills_notice_for(&profile, &untrusted, Some(&nested)).unwrap();
        assert!(
            notice.contains("1 project skill(s) found in")
                && notice.contains("hermes skills trust"),
            "{notice}"
        );
        assert!(project_skills_notice_for(&profile, &untrusted, Some(temp.path())).is_none());
        let trusted = json!({"skills": {
            "trusted_project_dirs": [repo.display().to_string()],
        }});
        assert!(untrusted_project_skills_root_for(&profile, &trusted, Some(&nested)).is_none());
        assert_eq!(
            project_skills_notice_for(&profile, &trusted, Some(&nested)).as_deref(),
            Some("◆ 1 project skill(s) loaded from this repo")
        );
        let disabled = json!({"skills": {
            "project_discovery": false,
            "trusted_project_dirs": [repo.display().to_string()],
        }});
        assert!(project_skills_notice_for(&profile, &disabled, Some(&nested)).is_none());
    }
}
