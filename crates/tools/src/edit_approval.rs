//! ACP pre-execution edit approval proposals and auto-approval policies.
//!
//! Mirrors upstream `acp_adapter/edit_approval.py`: supported file mutations (`write_file`,
//! patch replace/V4A) become an [`EditProposal`] before dispatch. The ACP session policy
//! (`ask` / `workspace_session` / `session`, selected by ACP modes) can auto-approve safe
//! workspace/temp-dir edits, but sensitive paths (`.git`, `.ssh`, `.env*`, private keys, including
//! symlink targets and literal `.git` link spellings) always require explicit approval. Proposal
//! preparation errors fail closed.

use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EditApprovalPolicy {
    #[default]
    Ask,
    WorkspaceSession,
    Session,
}

impl EditApprovalPolicy {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace_session" | "accept_edits" | "workspace" => Self::WorkspaceSession,
            "session" | "dont_ask" => Self::Session,
            _ => Self::Ask,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::WorkspaceSession => "workspace_session",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditProposal {
    pub tool_name: String,
    /// Display path (resolved absolute target, or comma-joined targets for multi-file V4A).
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: String,
    pub arguments: Value,
    /// Every resolved file the edit will actually touch.
    pub paths: Vec<String>,
    /// Target spellings exactly as the model wrote them (for literal `.git`/sensitive checks).
    pub literal_paths: Vec<String>,
}

const SENSITIVE_AUTO_APPROVE_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    "id_rsa",
    "id_ed25519",
];
const PATCH_SHAPE_ERROR: &str = "patch takes one of two shapes: path + old_string + new_string (find-and-replace), or patch alone (a V4A '*** Begin Patch' ... '*** End Patch' body). Send one and leave the other's fields out.";

static V4A_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\*\*\*\s*(?:Update|Add|Delete)\s+File:\s*(.+)$").expect("V4A file regex")
});
static V4A_MOVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\*\*\*\s*Move\s+File:\s*(.+?)\s*->\s*(.+)$").expect("V4A move regex")
});

fn expand_tilde(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" || raw.starts_with("~/") || raw.starts_with("~\\") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        if let Some(home) = home {
            let rest = raw.trim_start_matches('~').trim_start_matches(['/', '\\']);
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_target_path(raw: &str, cwd: &Path) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("path required".to_owned());
    }
    let expanded = expand_tilde(raw);
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    Ok(lexical_normalize(&joined))
}

fn read_text_if_exists(path: &Path) -> Result<Option<String>, String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Failed to read file: {path:?}: {error}")),
    };
    let metadata = if metadata.file_type().is_symlink() {
        std::fs::metadata(path).map_err(|_| format!("Failed to read file: {}", path.display()))?
    } else {
        metadata
    };
    if !metadata.is_file() {
        return Err(format!("Cannot edit non-file path: {}", path.display()));
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Failed to read file: {}: {error}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(Some(text.to_owned()))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(items)) => !items.is_empty(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PatchShape {
    Replace,
    V4a,
}

fn patch_shape(arguments: &Value) -> Option<PatchShape> {
    let v4a = arguments
        .get("patch")
        .and_then(Value::as_str)
        .is_some_and(|body| !body.chars().all(char::is_whitespace));
    let replace = truthy(arguments.get("path")) || truthy(arguments.get("old_string"));
    if v4a != replace {
        return Some(if v4a {
            PatchShape::V4a
        } else {
            PatchShape::Replace
        });
    }
    if !v4a {
        return None;
    }
    match arguments.get("mode").and_then(Value::as_str) {
        Some("replace") => Some(PatchShape::Replace),
        Some("patch") => Some(PatchShape::V4a),
        _ => None,
    }
}

fn extract_v4a_patch_paths(patch_body: &str) -> Vec<String> {
    let mut paths: Vec<String> = V4A_FILE_RE
        .captures_iter(patch_body)
        .filter_map(|captures| {
            captures
                .get(1)
                .map(|matched| matched.as_str().trim().to_owned())
        })
        .filter(|path| !path.is_empty())
        .collect();
    for captures in V4A_MOVE_RE.captures_iter(patch_body) {
        if let Some(source) = captures.get(1) {
            let source = source.as_str().trim();
            if !source.is_empty() {
                paths.push(source.to_owned());
            }
        }
        if let Some(target) = captures.get(2) {
            let target = target.as_str().trim();
            if !target.is_empty() {
                paths.push(target.to_owned());
            }
        }
    }
    paths
}

fn string_argument(arguments: &Value, key: &str) -> Option<String> {
    arguments.get(key).and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        _ => None,
    })
}

fn literal_arguments(arguments: &Value, tool_name: &str) -> Vec<String> {
    let mut literal = Vec::new();
    if let Some(path) = arguments.get("path").and_then(Value::as_str)
        && !path.trim().is_empty()
    {
        literal.push(path.to_owned());
    }
    if tool_name == "patch"
        && patch_shape(arguments) == Some(PatchShape::V4a)
        && let Some(body) = arguments.get("patch").and_then(Value::as_str)
    {
        literal.extend(extract_v4a_patch_paths(body));
    }
    literal
}

/// Build an edit proposal for supported file mutation calls (`write_file`, `patch`).
/// Returns `Ok(None)` for unrelated tools and `Err(detail)` for malformed edits.
pub fn build_edit_proposal(
    tool_name: &str,
    arguments: &Value,
    cwd: &Path,
) -> Result<Option<EditProposal>, String> {
    if !matches!(tool_name, "write_file" | "patch") {
        return Ok(None);
    }
    let literal_paths = literal_arguments(arguments, tool_name);
    match tool_name {
        "write_file" => {
            let raw_path = string_argument(arguments, "path").unwrap_or_default();
            let path = resolve_target_path(&raw_path, cwd)?;
            let Some(content) = arguments.get("content").filter(|value| !value.is_null()) else {
                return Err("content required".to_owned());
            };
            let new_text = match content {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let old_text = read_text_if_exists(&path)?;
            let display = path.to_string_lossy().into_owned();
            Ok(Some(EditProposal {
                tool_name: tool_name.to_owned(),
                path: display,
                old_text,
                new_text,
                arguments: arguments.clone(),
                paths: vec![path.to_string_lossy().into_owned()],
                literal_paths,
            }))
        }
        "patch" => match patch_shape(arguments) {
            None => Err(PATCH_SHAPE_ERROR.to_owned()),
            Some(PatchShape::Replace) => {
                let raw_path = string_argument(arguments, "path").unwrap_or_default();
                let path = resolve_target_path(&raw_path, cwd)?;
                let old_string = string_argument(arguments, "old_string")
                    .ok_or_else(|| "old_string and new_string required".to_owned())?;
                let new_string = string_argument(arguments, "new_string")
                    .ok_or_else(|| "old_string and new_string required".to_owned())?;
                let old_text = read_text_if_exists(&path)?
                    .ok_or_else(|| format!("Failed to read file: {}", path.display()))?;
                let replace_all = arguments
                    .get("replace_all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let new_text = crate::patch::preview_replacement(
                    &old_text,
                    &old_string,
                    &new_string,
                    replace_all,
                )?;
                let display = path.to_string_lossy().into_owned();
                Ok(Some(EditProposal {
                    tool_name: tool_name.to_owned(),
                    path: display,
                    old_text: Some(old_text),
                    new_text,
                    arguments: arguments.clone(),
                    paths: vec![path.to_string_lossy().into_owned()],
                    literal_paths,
                }))
            }
            Some(PatchShape::V4a) => {
                let Some(body) = arguments
                    .get("patch")
                    .and_then(Value::as_str)
                    .filter(|body| !body.is_empty())
                else {
                    return Err("patch content required".to_owned());
                };
                let raw_paths = extract_v4a_patch_paths(body);
                if raw_paths.is_empty() {
                    return Err("no file paths found in V4A patch".to_owned());
                }
                let mut paths = Vec::new();
                for raw in &raw_paths {
                    let resolved = resolve_target_path(raw, cwd)?;
                    let rendered = resolved.to_string_lossy().into_owned();
                    if !paths.contains(&rendered) {
                        paths.push(rendered);
                    }
                }
                let single = paths.len() == 1;
                let display = if single {
                    paths[0].clone()
                } else {
                    paths.join(", ")
                };
                let old_text = if single {
                    read_text_if_exists(Path::new(&paths[0]))?
                } else {
                    None
                };
                Ok(Some(EditProposal {
                    tool_name: tool_name.to_owned(),
                    path: display,
                    old_text,
                    new_text: body.to_owned(),
                    arguments: arguments.clone(),
                    paths,
                    literal_paths,
                }))
            }
        },
        _ => Ok(None),
    }
}

fn path_is_sensitive(path: &Path) -> bool {
    let lowered_parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str().map(str::to_ascii_lowercase),
            _ => None,
        })
        .collect();
    if lowered_parts
        .iter()
        .any(|part| part == ".git" || part == ".ssh")
    {
        return true;
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    SENSITIVE_AUTO_APPROVE_NAMES.contains(&name.as_str())
}

/// Resolve symlinks like Python `Path.resolve(strict=False)`; unresolvable paths return `None`
/// so sensitive-path checks fail closed and ask.
fn resolve_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = path;
    loop {
        match std::fs::symlink_metadata(current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    // A symlink whose target cannot be resolved (e.g. loop) fails closed.
                    return None;
                }
                let canonical = std::fs::canonicalize(current).ok()?;
                let mut resolved = canonical;
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Some(lexical_normalize(&resolved));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = current.parent()?;
                if let Some(name) = current.file_name() {
                    missing.push(name.to_os_string());
                }
                current = parent;
            }
            Err(_) => return None,
        }
    }
}

fn is_sensitive_resolved_path(raw: &str, cwd: &Path) -> bool {
    let expanded = expand_tilde(raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    if path_is_sensitive(&candidate) {
        return true;
    }
    match resolve_best_effort(&candidate) {
        Some(resolved) => path_is_sensitive(&resolved),
        None => true,
    }
}

/// Whether an ACP edit proposal may bypass the permission prompt under `policy`.
///
/// `ask` never auto-approves; `session` allows non-sensitive edits anywhere; `workspace_session`
/// requires every target (after symlink resolution) to live inside the session cwd or the system
/// temp directory. Sensitive paths still ask under every autonomous policy.
pub fn should_auto_approve(
    proposal: &EditProposal,
    policy: EditPolicyInput<'_>,
    cwd: &Path,
) -> bool {
    let policy = match policy {
        EditPolicyInput::Policy(policy) => policy,
        EditPolicyInput::Text(raw) => EditApprovalPolicy::parse(raw),
    };
    if policy == EditApprovalPolicy::Ask {
        return false;
    }
    let paths: Vec<String> = if proposal.paths.is_empty() {
        vec![proposal.path.clone()]
    } else {
        proposal.paths.clone()
    };
    if paths
        .iter()
        .any(|path| is_sensitive_resolved_path(path, cwd))
    {
        return false;
    }
    if proposal
        .literal_paths
        .iter()
        .any(|literal| path_is_sensitive(&expand_tilde(literal)))
    {
        return false;
    }
    if policy == EditApprovalPolicy::Session {
        return true;
    }
    let Some(temp_root) = resolve_best_effort(&std::env::temp_dir()) else {
        return false;
    };
    let workspace = resolve_best_effort(cwd);
    let mut resolved_paths = Vec::with_capacity(paths.len());
    for path in &paths {
        let expanded = expand_tilde(path);
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(expanded)
        };
        let Some(resolved) = resolve_best_effort(&candidate) else {
            return false;
        };
        resolved_paths.push(resolved);
    }
    resolved_paths.iter().all(|path| {
        path.starts_with(&temp_root)
            || workspace
                .as_ref()
                .is_some_and(|workspace| path.starts_with(workspace))
    })
}

/// Convenience wrapper accepting a policy string (`accept_edits`, `dont_ask`, ...).
pub fn should_auto_approve_str(proposal: &EditProposal, policy: &str, cwd: &Path) -> bool {
    should_auto_approve(proposal, EditPolicyInput::Text(policy), cwd)
}

/// Policy input accepted by [`should_auto_approve`]: typed policy or upstream config string.
#[derive(Clone, Copy, Debug)]
pub enum EditPolicyInput<'a> {
    Policy(EditApprovalPolicy),
    Text(&'a str),
}

impl<'a> From<EditApprovalPolicy> for EditPolicyInput<'a> {
    fn from(policy: EditApprovalPolicy) -> Self {
        Self::Policy(policy)
    }
}

impl<'a> From<&'a str> for EditPolicyInput<'a> {
    fn from(raw: &'a str) -> Self {
        Self::Text(raw)
    }
}

/// JSON tool error returned for denied edits (matches upstream's error envelope).
pub fn denied_tool_error(detail: &str) -> String {
    json!({ "error": detail }).to_string()
}

/// Default denial text for a client-rejected edit.
pub const EDIT_DENIED_MESSAGE: &str = "Edit approval denied by ACP client; file was not modified.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_write_patch_and_v4a_proposals_with_literal_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();
        let proposal = build_edit_proposal(
            "write_file",
            &json!({"path": "sample.txt", "content": "new\n"}),
            dir.path(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(proposal.old_text.as_deref(), Some("alpha\nbeta\n"));
        assert_eq!(proposal.new_text, "new\n");
        assert!(proposal.path.ends_with("sample.txt"));

        let replace = build_edit_proposal(
            "patch",
            &json!({"mode": "replace", "path": "sample.txt", "old_string": "beta\n", "new_string": "gamma\n"}),
            dir.path(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(replace.new_text, "alpha\ngamma\n");
        assert_eq!(replace.old_text.as_deref(), Some("alpha\nbeta\n"));

        let v4a = build_edit_proposal(
            "patch",
            &json!({"patch": "*** Begin Patch\n*** Add File: a.txt\n+x\n*** Update File: b.txt\n-a\n+b\n*** End Patch"}),
            dir.path(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v4a.paths.len(), 2);
        assert_eq!(v4a.literal_paths, vec!["a.txt", "b.txt"]);
        assert!(v4a.old_text.is_none());
    }

    #[test]
    fn auto_approval_policies_cover_workspace_temp_sensitive_and_multifile_v4a() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let tmp_file = std::env::temp_dir().join(format!(
            "hermes-acp-auto-approve-{}.txt",
            std::process::id()
        ));
        let safe = build_edit_proposal(
            "write_file",
            &json!({"path": "src.py", "content": "x"}),
            &workspace,
        )
        .unwrap()
        .unwrap();
        assert!(!should_auto_approve(&safe, "ask".into(), &workspace));
        assert!(should_auto_approve(
            &safe,
            "workspace_session".into(),
            &workspace
        ));
        assert!(should_auto_approve(&safe, "session".into(), &workspace));

        let tmp_proposal = EditProposal {
            tool_name: "write_file".to_owned(),
            path: tmp_file.to_string_lossy().into_owned(),
            old_text: None,
            new_text: "x".to_owned(),
            arguments: json!({}),
            paths: vec![tmp_file.to_string_lossy().into_owned()],
            literal_paths: vec![tmp_file.to_string_lossy().into_owned()],
        };
        assert!(should_auto_approve(
            &tmp_proposal,
            EditApprovalPolicy::WorkspaceSession.into(),
            &workspace
        ));

        let env = build_edit_proposal(
            "write_file",
            &json!({"path": ".env", "content": "SECRET=x"}),
            &workspace,
        )
        .unwrap()
        .unwrap();
        assert!(!should_auto_approve(&env, "session".into(), &workspace));
        assert!(!should_auto_approve(
            &env,
            "workspace_session".into(),
            &workspace
        ));

        let hidden = "*** Update File: .env\n@@\n+SECRET=x\n*** Update File: src/ok.py\n@@\n+ok\n";
        let multi = build_edit_proposal("patch", &json!({"patch": hidden}), &workspace)
            .unwrap()
            .unwrap();
        assert!(!should_auto_approve(&multi, "session".into(), &workspace));
        let outside = std::env::current_exe().expect("current test executable");
        assert!(!outside.starts_with(&workspace));
        let escape = format!(
            "*** Update File: src/ok.py\n@@\n+ok\n*** Update File: {}\n@@\n+evil\n",
            outside.display()
        );
        let escaped = build_edit_proposal("patch", &json!({"patch": escape}), &workspace)
            .unwrap()
            .unwrap();
        assert!(!should_auto_approve(
            &escaped,
            "workspace_session".into(),
            &workspace
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_sensitive_and_literal_git_link_still_ask() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let secret = workspace.join(".env");
        std::fs::write(&secret, "SECRET=x\n").unwrap();
        let link = workspace.join("link.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let proposal = build_edit_proposal(
            "write_file",
            &json!({"path": link.to_string_lossy(), "content": "attacker\n"}),
            &workspace,
        )
        .unwrap()
        .unwrap();
        assert!(!should_auto_approve(
            &proposal,
            "session".into(),
            &workspace
        ));

        let gitdir = workspace.join("gitdir").join("hooks");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::os::unix::fs::symlink(workspace.join("gitdir"), workspace.join(".git")).unwrap();
        let hook = workspace.join(".git").join("hooks").join("pre-commit");
        let hook_proposal = build_edit_proposal(
            "write_file",
            &json!({"path": hook.to_string_lossy(), "content": "#!/bin/sh\n"}),
            &workspace,
        )
        .unwrap()
        .unwrap();
        assert!(!should_auto_approve(
            &hook_proposal,
            "workspace_session".into(),
            &workspace
        ));
    }

    #[test]
    fn malformed_patch_fails_closed_and_non_edit_tools_return_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            build_edit_proposal("read_file", &json!({}), dir.path())
                .unwrap()
                .is_none()
        );
        assert!(build_edit_proposal("patch", &json!({"mode": "replace"}), dir.path()).is_err());
        assert!(
            build_edit_proposal(
                "patch",
                &json!({"patch": "*** Begin Patch\n*** End Patch"}),
                dir.path()
            )
            .is_err()
        );
    }
}
